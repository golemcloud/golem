//! The control items of a session or a `run` call: what Ctrl+C and Ctrl+D send, and the hang-up
//! of an idle session. They arrive apart from the input, so an item never ends the input stream.
//! A session's caller hands each item to [`super::SessionInput::control`], so it acts after the
//! input bytes sent before it and before those sent after it.

/// One control item (see [`super::SessionInput::control`] and [`super::Session::set_control`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlItem {
    /// Ctrl+C: drops the queued input, and sends INT to the foreground command; at the prompt it
    /// sends no signal, and drops the unfinished command.
    Cancel,
    /// Ctrl+D on an empty line: the end of the foreground command's input, or at the prompt
    /// the end of the shell.
    EndOfInput,
    /// The hang-up of an idle session. It has no effect yet.
    HangUp,
}

/// Acts on a call's `items` as they arrive, for as long as its script runs. The script runs as
/// process `$$` of `table`, so `cancel` sends INT to it and everything it started. A call reads
/// no input, so `end-of-input` changes nothing.
#[cfg(target_arch = "wasm32")]
pub(super) async fn follow(
    mut items: futures::stream::LocalBoxStream<'static, ControlItem>,
    table: brush_core::process_table::ProcessTable,
) -> std::convert::Infallible {
    use brush_core::execution::process::{self, signals};
    use futures::StreamExt;
    while let Some(item) = items.next().await {
        match item {
            ControlItem::Cancel => {
                process::signal_process_group(&table, table.shell_pid(), signals::INT);
            }
            ControlItem::EndOfInput => {}
            ControlItem::HangUp => log::info!("hang-up received; it has no effect"),
        }
    }
    std::future::pending().await
}

#[cfg(all(test, target_arch = "wasm32"))]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    use super::ControlItem;
    use crate::commands::{
        CommandDescriptor, CommandFuture, CommandInvoker, CommandOutput, OutputWriter,
        PreparedCommand,
    };
    use crate::session::{AgentIdentity, Session, SessionInput, SessionOutput};

    /// One step of what a caller sends a session.
    enum Step {
        Input(&'static str),
        Control(ControlItem),
        Wait,
        /// The caller's stdin fails (see [`SessionInput::hang_up`]).
        InputFails,
        /// The caller takes the write that it holds (see [`session_holding_stderr`]).
        ReleaseOutput,
    }
    use Step::{Control, Input, InputFails, ReleaseOutput, Wait};

    /// How long a step waits: long enough for the shell to take its turns.
    const TURN: Duration = Duration::from_millis(100);

    /// How long a session may run: a control item that stops nothing fails its test, not hangs it.
    const LIMIT: Duration = Duration::from_secs(20);

    #[derive(Default)]
    struct Collected {
        stdout: Vec<Vec<u8>>,
        stderr: Vec<u8>,
        /// The text of a stderr write that the caller holds, and the release of that write.
        hold: Option<(&'static str, futures::channel::oneshot::Receiver<()>)>,
    }

    impl SessionOutput for Collected {
        async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
            self.stdout.push(bytes);
            Ok(())
        }
        async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
            let held = self.hold.as_ref().is_some_and(|(text, _)| {
                bytes
                    .windows(text.len())
                    .any(|window| window == text.as_bytes())
            });
            if let Some((_, release)) = self.hold.take_if(|_| held) {
                let _ = release.await;
            }
            self.stderr.extend(bytes);
            Ok(())
        }
    }

    /// A session's exit status, its stdout after the first prompt, and its stderr.
    struct Outcome {
        code: u8,
        stdout: String,
        stderr: String,
    }

    /// Runs a session that gets `steps` in order and `PS1='$ '` first. Its input never ends,
    /// so only the shell ends the session. `setup` runs on the session before it starts.
    fn session_with(steps: Vec<Step>, setup: impl FnOnce(&mut Session)) -> Outcome {
        run_session(steps, setup, None)
    }

    fn session(steps: Vec<Step>) -> Outcome {
        session_with(steps, |_| {})
    }

    /// Runs a session as [`session`] does, but the caller holds the first stderr write that
    /// holds `text` until the step [`ReleaseOutput`], as a slow caller does.
    fn session_holding_stderr(text: &'static str, steps: Vec<Step>) -> Outcome {
        run_session(steps, |_| {}, Some(text))
    }

    fn run_session(
        steps: Vec<Step>,
        setup: impl FnOnce(&mut Session),
        hold: Option<&'static str>,
    ) -> Outcome {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let mut session = Session::new_interactive_with_execution_services(
                crate::ExecutionServices::default(),
            )
            .await
            .unwrap();
            setup(&mut session);
            let input = SessionInput::default();
            input.push(b"PS1='$ '\n");
            let (release, held) = futures::channel::oneshot::channel();
            let caller = {
                let input = input.clone();
                let mut release = Some(release);
                async move {
                    for step in steps {
                        match step {
                            Input(text) => input.push(text.as_bytes()),
                            Control(item) => input.control(item),
                            Wait => tokio::time::sleep(TURN).await,
                            InputFails => input.hang_up(),
                            ReleaseOutput => {
                                if let Some(release) = release.take() {
                                    let _ = release.send(());
                                }
                            }
                        }
                    }
                    std::future::pending::<()>().await;
                }
            };
            let identity = AgentIdentity::from_env(|_| None);
            let mut output = Collected {
                hold: hold.map(|text| (text, held)),
                ..Collected::default()
            };
            let code = {
                let shell = std::pin::pin!(session.interact(input, &identity, &mut output));
                let caller = std::pin::pin!(caller);
                match tokio::time::timeout(LIMIT, futures::future::select(shell, caller)).await {
                    Ok(futures::future::Either::Left((code, _))) => code,
                    Ok(futures::future::Either::Right(((), _))) => unreachable!(),
                    Err(_) => panic!("the session did not end within {LIMIT:?}"),
                }
            };
            Outcome {
                code,
                stdout: String::from_utf8(output.stdout[1..].concat()).unwrap(),
                stderr: String::from_utf8(output.stderr).unwrap(),
            }
        }))
    }

    /// Ctrl+C during a loop of builtins stops the loop only: the prompt returns, the shell keeps
    /// its variables, `$?` is 130, and the next command runs to its end, uncancelled.
    #[test]
    fn a_cancel_stops_the_running_loop_and_the_session_goes_on() {
        let run = session(vec![
            Input("N=5\n"),
            Input("while true; do :; done\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo $N $?\n"),
            Input("for i in 1 2 3; do echo $i; done\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ $ 5 130\n$ 1\n2\n3\n$ ", "\nexit\n")
        );
    }

    /// Ctrl+C at the `$` prompt, before the shell has read any of the next command, changes
    /// nothing: the caller clears the line it edits, and the shell ignores the cancel. `$?` stays,
    /// and no new line starts.
    #[test]
    fn a_cancel_at_an_idle_prompt_changes_nothing() {
        let run = session(vec![
            Input("false\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo $?\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ 1\n$ ", "exit\n")
        );
    }

    /// Ctrl+C at the `$` prompt keeps the input sent before it, also when that input comes in the
    /// same turn, before the shell reads it: the command runs, and `$?` stays.
    #[test]
    fn a_cancel_at_an_idle_prompt_keeps_the_input_sent_before_it() {
        let run = session(vec![
            Wait,
            Input("echo sent-before\n"),
            Control(ControlItem::Cancel),
            Input("echo sent-after $?\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ sent-before\n$ sent-after 0\n$ ", "exit\n")
        );
    }

    /// Ctrl+C while a line runs drops only the input sent before it, also when the input after
    /// it comes in the same turn, before the shell reads anything.
    #[test]
    fn a_cancel_keeps_the_input_sent_after_it() {
        let run = session(vec![
            Input("sleep 30\n"),
            Wait,
            Input("echo discard-me\n"),
            Control(ControlItem::Cancel),
            Input("echo keep-me $?\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ keep-me 130\n$ ", "\nexit\n")
        );
    }

    /// Ctrl+C at the continuation prompt drops the unfinished command and the input queued
    /// before it, a Ctrl+D included, as in bash: the lines after it run on their own, once.
    #[test]
    fn a_cancel_at_the_continuation_prompt_drops_the_unfinished_command() {
        let run = session(vec![
            Input("for i in 1 2; do\n"),
            Wait,
            Control(ControlItem::EndOfInput),
            Control(ControlItem::Cancel),
            Wait,
            Input("echo next $?\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ > $ next 130\n$ ", "\nexit\n")
        );
    }

    /// A file name that no other test uses.
    fn unique_file(name: &str) -> String {
        format!(
            "/tmp/control-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    /// When stdin fails while the shell handles a cancel at the continuation prompt, the session
    /// ends once: the EXIT trap runs once, as when stdin fails with no cancel. The default
    /// prompt, which runs nothing, does not end the shell for it.
    #[test]
    fn a_stdin_failure_with_a_cancel_at_the_continuation_prompt_runs_the_exit_trap_once() {
        let log = unique_file("exit-trap");
        let setup = format!("unset PS1; trap 'echo ran >> {log}' EXIT\n").leak();
        let run = session(vec![
            Input(setup),
            Input("for i in 1; do\n"),
            Wait,
            Control(ControlItem::Cancel),
            InputFails,
        ]);
        let runs = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        assert_eq!((run.code, runs.as_str()), (129, "ran\n"));
    }

    /// When stdin fails in the same turn as a cancel of a command that runs, the session ends as
    /// on a hang-up, as in bash: the EXIT trap runs once, and the status is 129.
    #[test]
    fn a_stdin_failure_with_a_cancel_while_a_command_runs_runs_the_exit_trap() {
        let log = unique_file("exit-trap-line");
        let setup = format!("trap 'echo ran >> {log}' EXIT\n").leak();
        let run = session(vec![
            Input(setup),
            Input("sleep 30\n"),
            Wait,
            Control(ControlItem::Cancel),
            InputFails,
        ]);
        let runs = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        assert_eq!((run.code, runs.as_str()), (129, "ran\n"));
    }

    /// When stdin fails in the same turn as a cancel while the shell expands a slow `PS2`, the
    /// session ends as on a hang-up, as in bash: the EXIT trap runs once, and the status is 129.
    #[test]
    fn a_stdin_failure_with_a_cancel_in_the_expansion_of_ps2_runs_the_exit_trap() {
        let log = unique_file("exit-trap-ps2");
        let flag = unique_file("slow-ps2-hang-up");
        let setup = format!(
            "trap 'echo ran >> {log}' EXIT; touch {flag}; PS2='$(if [ -e {flag} ]; then rm {flag}; sleep 30; fi)> '\n"
        )
        .leak();
        let run = session(vec![
            Input(setup),
            Input("for i in 1; do\n"),
            Wait,
            Wait,
            Control(ControlItem::Cancel),
            InputFails,
        ]);
        let runs = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        assert_eq!((run.code, runs.as_str()), (129, "ran\n"));
    }

    /// Ctrl+C while the EXIT trap runs after an end of input at the prompt stops the trap, as in
    /// bash, and the shell exits with the status that it exits with.
    #[test]
    fn a_cancel_stops_the_exit_trap_after_an_end_of_input_and_keeps_the_exit_status() {
        let run = session(vec![
            Input("trap 'sleep 30; echo trap-done' EXIT\n"),
            Input("(exit 5)\n"),
            Wait,
            Control(ControlItem::EndOfInput),
            Wait,
            Control(ControlItem::Cancel),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (5, "$ $ $ ", "exit\n\n")
        );
    }

    /// Ctrl+C while the EXIT trap runs after `exit` stops the trap, as in bash, and the shell
    /// exits with the status that `exit` gave, not `$?`.
    #[test]
    fn a_cancel_stops_the_exit_trap_after_exit_and_keeps_the_exit_status() {
        let run = session(vec![
            Input("trap 'sleep 30; echo trap-done' EXIT\n"),
            Input("(exit 5)\n"),
            Input("exit 6\n"),
            Wait,
            Control(ControlItem::Cancel),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (6, "$ $ $ ", "exit\n\n")
        );
    }

    /// Ctrl+C while the shell expands `PS1` stops the expansion, as in bash: the shell writes a
    /// newline, sets `$?` to 130 and shows a new prompt. `PS1` here waits only once.
    #[test]
    fn a_cancel_stops_the_expansion_of_ps1() {
        let flag = unique_file("slow-ps1");
        let setup =
            format!("touch {flag}; PS1='$(if [ -e {flag} ]; then rm {flag}; sleep 30; fi)$ '\n");
        let run = session(vec![
            Input(setup.leak()),
            Wait,
            Wait,
            Control(ControlItem::Cancel),
            Input("echo after=$?\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (37, "$ $ after=130\n$ ", "\nexit\n")
        );
    }

    /// Ctrl+C while the shell expands `PS2` stops the expansion and drops the unfinished
    /// command, as in bash: one newline, `$?` 130, and a new `PS1` prompt.
    #[test]
    fn a_cancel_stops_the_expansion_of_ps2_and_drops_the_unfinished_command() {
        let flag = unique_file("slow-ps2");
        let setup =
            format!("touch {flag}; PS2='$(if [ -e {flag} ]; then rm {flag}; sleep 30; fi)> '\n");
        let run = session(vec![
            Input(setup.leak()),
            Input("for i in 1; do\n"),
            Wait,
            Wait,
            Control(ControlItem::Cancel),
            Input("echo after=$?\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (37, "$ $ $ after=130\n$ ", "\nexit\n")
        );
    }

    /// Ctrl+C after the shell has expanded `PS1`, while the caller has not yet taken what the
    /// expansion wrote, finds the idle `$` prompt and changes nothing: the input queued before
    /// it runs, and `$?` stays.
    #[test]
    fn a_cancel_after_the_expansion_of_ps1_keeps_the_queued_input() {
        let run = session_holding_stderr(
            "prompt-output",
            vec![
                Input("PS1='$(echo prompt-output >&2)$ '\n"),
                Wait,
                Input("echo queued $?\n"),
                Control(ControlItem::Cancel),
                Input("exit 37\n"),
                ReleaseOutput,
            ],
        );
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (
                37,
                "$ $ queued 0\n$ ",
                "prompt-output\nprompt-output\nexit\n"
            )
        );
    }

    /// Ctrl+C after the shell has expanded `PS1`, while it stops a job that the expansion left
    /// and that ignores HUP, finds the idle `$` prompt and changes nothing: the input queued
    /// before it runs, and `$?` stays.
    #[test]
    fn a_cancel_while_the_shell_stops_the_jobs_of_ps1_keeps_the_queued_input() {
        let run = session(vec![
            Input("PS1='$( (trap \"\" HUP; sleep 30) >/dev/null 2>&1 & )$ '\n"),
            Wait,
            Wait,
            Input("echo queued $?\n"),
            Control(ControlItem::Cancel),
            Input("echo after=$?\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str()),
            (37, "$ $ queued 0\n$ after=0\n$ ")
        );
    }

    /// Ctrl+C while the shell expands a slow `PS2` under an INT trap stops the expansion but keeps
    /// the unfinished command, as in bash: the lines after it complete the loop, and `$?` stays.
    /// Unlike bash, the trap does not run at the prompt.
    #[test]
    fn a_cancel_in_the_expansion_of_ps2_with_an_int_trap_keeps_the_unfinished_command() {
        let flag = unique_file("slow-ps2-int-trap");
        let setup = format!(
            "trap 'echo caught' INT; touch {flag}; PS2='$(if [ -e {flag} ]; then rm {flag}; sleep 30; fi)> '\n"
        );
        let run = session(vec![
            Input(setup.leak()),
            Input("for i in 1; do\n"),
            Wait,
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo after=$?\n"),
            Input("done\n"),
            Input("echo last=$?\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (37, "$ $ > > after=0\n$ last=0\n$ ", "exit\n")
        );
    }

    /// Ctrl+C while `cat` waits for input stops it: the prompt returns, and `$?` is 130.
    #[test]
    fn a_cancel_stops_a_command_that_waits_for_input() {
        let run = session(vec![
            Input("cat\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo $?\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ 130\n$ ", "\nexit\n")
        );
    }

    /// Ctrl+C while `read` waits for input runs the INT trap at once, as in bash. A trap that
    /// exits ends the shell with its status, though no more input comes.
    #[test]
    fn a_cancel_runs_the_int_trap_while_read_waits_and_the_trap_can_exit() {
        let run = session(vec![
            Input("trap 'echo caught; exit 43' INT\n"),
            Input("read x\n"),
            Wait,
            Control(ControlItem::Cancel),
        ]);
        assert_eq!((run.code, run.stdout.as_str()), (43, "$ $ caught\n"));
    }

    /// Ctrl+C while `read` waits for input runs the INT trap at once, as in bash. A trap that
    /// returns lets `read` go on: `read` then sets `x` to the line sent after the cancel, over
    /// the trap's value, and its status is 0.
    #[test]
    fn a_cancel_runs_the_int_trap_while_read_waits_and_read_goes_on() {
        let run = session(vec![
            Input("trap 'echo caught; x=from-trap' INT\n"),
            Input("read x; echo \"after-read=$? x=$x\"\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("hello\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ caught\nafter-read=0 x=hello\n$ ", "exit\n")
        );
    }

    /// A `read -t` deadline that passes while the INT trap runs ends `read` when the trap
    /// returns, as in bash, though input waits: `read` keeps the part of the line that it read,
    /// its status is 142, and the shell runs the waiting input as the next command.
    #[test]
    fn a_read_deadline_that_passes_while_the_int_trap_runs_ends_read() {
        let mut steps = vec![
            Input("trap 'sleep 3' INT; read -t 1 x; echo \"after-read=$? x=$x\"\n"),
            Wait,
            Input("hel"),
            Wait,
            Control(ControlItem::Cancel),
        ];
        steps.extend((0..13).map(|_| Wait));
        steps.push(Input("echo next\n"));
        steps.extend((0..25).map(|_| Wait));
        steps.push(Input("exit\n"));
        let run = session(steps);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ after-read=142 x=hel\n$ next\n$ ", "exit\n")
        );
    }

    /// Ctrl+C while `mapfile` waits for input runs the INT trap at once, as in bash. A trap that
    /// exits ends the shell with its status, though no more input comes.
    #[test]
    fn a_cancel_runs_the_int_trap_while_mapfile_waits_and_the_trap_can_exit() {
        let run = session(vec![
            Input("trap 'echo caught; exit 43' INT\n"),
            Input("mapfile x\n"),
            Wait,
            Control(ControlItem::Cancel),
        ]);
        assert_eq!((run.code, run.stdout.as_str()), (43, "$ $ caught\n"));
    }

    /// Ctrl+C while `mapfile` holds part of a line runs the INT trap at once, as in bash: the
    /// handler sees `$?` of the command before `mapfile`. A trap that returns lets `mapfile` go
    /// on with the part of the line that it read.
    #[test]
    fn a_cancel_runs_the_int_trap_while_mapfile_waits_and_mapfile_goes_on() {
        let run = session(vec![
            Input("trap 'echo \"caught $?\"' INT\n"),
            Input("false; mapfile -n 1 x; echo \"after=$? x=${x[0]}\"\n"),
            Wait,
            Input("hel"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("lo\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ caught 1\nafter=0 x=hello\n\n$ ", "exit\n")
        );
    }

    /// Ctrl+C while `select` waits for its reply runs the INT trap at once, as in bash. A trap
    /// that exits ends the shell with its status, though no more input comes.
    #[test]
    fn a_cancel_runs_the_int_trap_while_select_waits_and_the_trap_can_exit() {
        let run = session(vec![
            Input("trap 'echo caught; exit 43' INT\n"),
            Input("select x in a b; do break; done\n"),
            Wait,
            Control(ControlItem::Cancel),
        ]);
        assert_eq!((run.code, run.stdout.as_str()), (43, "$ $ caught\n"));
    }

    /// Ctrl+C while `select` holds part of its reply runs the INT trap at once, as in bash: the
    /// handler sees `$?` of the command before `select`. A trap that returns lets `select` go
    /// on with the part of the reply that it read, and it shows no new prompt.
    #[test]
    fn a_cancel_runs_the_int_trap_while_select_waits_and_select_goes_on() {
        let run = session(vec![
            Input("trap 'echo \"caught $?\"' INT\n"),
            Input("false; select x in a b; do echo \"x=$x REPLY=$REPLY\"; break; done\n"),
            Wait,
            Input("2"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ caught 1\nx=b REPLY=2\n$ ", "1) a\n2) b\n#? exit\n")
        );
    }

    /// A bound tool whose call never ends; it records when the shell drops the call.
    struct Waiting(Arc<AtomicBool>);

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl CommandInvoker for Waiting {
        fn prepare(
            &self,
            _: &str,
            _: &[String],
            _: &std::collections::HashMap<String, String>,
        ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
            Ok(Box::new(Waiting(self.0.clone())))
        }
    }

    impl PreparedCommand for Waiting {
        fn takes_stdin(&self) -> bool {
            false
        }
        fn invoke<'a>(
            &'a self,
            _: Option<Vec<u8>>,
            _: OutputWriter<'a>,
            _: OutputWriter<'a>,
        ) -> CommandFuture<'a> {
            let dropped = Dropped(self.0.clone());
            Box::pin(async move {
                let _dropped = dropped;
                std::future::pending().await
            })
        }
    }

    /// Ctrl+C during a pipeline of a bound tool and a builtin loop stops both: the tool's call is
    /// dropped, which cancels it, and the shell keeps its variables.
    #[test]
    fn a_cancel_stops_a_pipeline_of_a_bound_tool_and_a_builtin() {
        let dropped = Arc::new(AtomicBool::new(false));
        let invoker = Arc::new(Waiting(dropped.clone()));
        let run = session_with(
            vec![
                Input("x=kept\n"),
                Input("waiting | while :; do :; done\n"),
                Wait,
                Control(ControlItem::Cancel),
                Wait,
                Input("echo $x\n"),
                Input("exit\n"),
            ],
            |session| {
                let descriptor = CommandDescriptor {
                    name: "waiting".into(),
                    help: String::new(),
                };
                let shadowed = session
                    .register_commands(vec![descriptor], invoker)
                    .unwrap();
                assert!(shadowed.is_empty());
            },
        );
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ $ kept\n$ ", "\nexit\n")
        );
        assert!(dropped.load(Ordering::SeqCst), "the tool's call runs on");
    }

    /// Ctrl+C drops the input queued before it, behind the command it stops, as a terminal
    /// flushes its input; what comes after the cancel runs.
    #[test]
    fn a_cancel_drops_the_input_queued_behind_the_command() {
        let run = session(vec![
            Input("while :; do :; done\n"),
            Wait,
            Input("echo typed\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo next\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ next\n$ ", "\nexit\n")
        );
    }

    /// A cancel inside a function leaves nothing of the function behind: its `local -` options
    /// come back, as in bash, so `set -u` in it does not outlive it.
    #[test]
    fn a_cancel_inside_a_function_restores_its_local_options() {
        let run = session(vec![
            Input("f() { local -; set -u; while :; do :; done; }; f\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo [$UNSET_X] $?\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ [] 130\n$ ", "\nexit\n")
        );
    }

    /// A cancel inside a function keeps the caller's RETURN trap, which the function put aside
    /// while it ran, as in bash.
    #[test]
    fn a_cancel_inside_a_function_keeps_the_callers_return_trap() {
        let run = session(vec![
            Input("trap 'echo restored' RETURN; trap -p RETURN\n"),
            Input("f() { echo started; sleep 30; }; f\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo status=$?; trap -p RETURN\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (
                37,
                "$ trap -- 'echo restored' RETURN\n$ started\n$ status=130\n\
                 trap -- 'echo restored' RETURN\n$ ",
                "\nexit\n"
            )
        );
    }

    /// A cancel in nested functions puts back the RETURN traps they put aside from the innermost
    /// outward, as in bash: `f`'s own trap comes back and stays. Unlike bash, no RETURN trap runs.
    #[test]
    fn a_cancel_in_nested_functions_puts_back_the_return_traps_innermost_first() {
        let run = session(vec![
            Input("trap 'echo restored' RETURN\n"),
            Input("g() { echo in-g; sleep 30; }; f() { trap 'echo f-trap' RETURN; g; }; f\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("echo status=$?; trap -p RETURN\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (
                37,
                "$ $ in-g\n$ status=130\ntrap -- 'echo f-trap' RETURN\n$ ",
                "\nexit\n"
            )
        );
    }

    /// A cancelled loop leaves no loop behind: `break` at the prompt then fails as in a fresh
    /// session.
    #[test]
    fn a_cancelled_loop_leaves_no_loop_behind() {
        let fresh = session(vec![Input("break; echo st=$?\n"), Input("exit\n")]);
        let run = session(vec![
            Input("while :; do :; done\n"),
            Wait,
            Control(ControlItem::Cancel),
            Wait,
            Input("break; echo st=$?\n"),
            Input("exit\n"),
        ]);
        assert!(fresh.stderr.contains("break"), "{}", fresh.stderr);
        assert_eq!(run.stderr, format!("\n{}", fresh.stderr));
        assert_eq!(run.stdout, format!("$ {}", fresh.stdout));
    }

    /// Ctrl+D ends the foreground command's input once: `cat` ends with what it read, and the
    /// next command reads the session's input as before.
    #[test]
    fn end_of_input_ends_the_foreground_command_only() {
        let file = format!(
            "/tmp/control-end-of-input-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let cat = format!("cat > {file}\n").leak();
        let show = format!("cat {file}; rm {file}\n").leak();
        let run = session(vec![
            Input(cat),
            Wait,
            Input("abc\n"),
            Wait,
            Control(ControlItem::EndOfInput),
            Wait,
            Input("read x; echo got=$x\n"),
            Input("hello\n"),
            Input(show),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ $ got=hello\n$ abc\n$ ", "exit\n")
        );
    }

    /// Ctrl+D during a command that does not read its input ends nothing: the command runs to its
    /// end, and the prompt reads the next commands, as bash does when the terminal's Ctrl+D
    /// reaches no reader before the command ends.
    #[test]
    fn end_of_input_that_no_command_reads_does_not_end_the_shell() {
        let run = session(vec![
            Input("echo started; sleep 0.4; echo finished\n"),
            Wait,
            Control(ControlItem::EndOfInput),
            Wait,
            Wait,
            Wait,
            Wait,
            Input("echo next\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (37, "$ started\nfinished\n$ next\n$ ", "exit\n")
        );
    }

    /// Ctrl+D at the prompt ends the shell with the last status, as interactive bash does, while
    /// the session's input stays open.
    #[test]
    fn end_of_input_at_the_prompt_exits_with_the_last_status() {
        let run = session(vec![
            Input("false\n"),
            Wait,
            Control(ControlItem::EndOfInput),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (1, "$ $ ", "exit\n")
        );
    }

    /// Ctrl+D at the prompt comes before the input sent after it, also in the same turn: the
    /// shell ends with the last status, and the later lines never run.
    #[test]
    fn end_of_input_comes_before_the_input_sent_after_it() {
        let run = session(vec![
            Input("false\n"),
            Wait,
            Control(ControlItem::EndOfInput),
            Input("echo after-eof\n"),
            Input("exit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (1, "$ $ ", "exit\n")
        );
    }

    /// Ctrl+D after a partial line ends no line, as in bash at a terminal: the shell reads on,
    /// and the input sent after it joins the partial line.
    #[test]
    fn end_of_input_after_a_partial_line_ends_no_line() {
        let run = session(vec![
            Wait,
            Input("echo before"),
            Control(ControlItem::EndOfInput),
            Input("echo after\nexit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (37, "$ beforeecho after\n$ ", "exit\n")
        );
    }

    /// An end of input that the caller types ahead while a command that does not read `stdin`
    /// runs ends with that command's line, as in bash with readline: a command that the caller
    /// queued before it reads the input after it, and the next end of input ends that command.
    #[test]
    fn an_end_of_input_typed_ahead_during_a_command_ends_with_its_line() {
        let mut steps = vec![
            Input("sleep 0.3\n"),
            Wait,
            Input("cat; echo after-cat=$?\n"),
            Control(ControlItem::EndOfInput),
            Input("echo next\n"),
        ];
        steps.extend((0..5).map(|_| Wait));
        steps.extend([Control(ControlItem::EndOfInput), Input("exit 37\n")]);
        let run = session(steps);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (37, "$ $ echo next\nafter-cat=0\n$ ", "exit\n")
        );
    }

    /// An end of input after a partial line ends no line also once the shell has taken those
    /// bytes, as it takes a full queue of 64 KiB with no newline: the bytes after it join the
    /// line.
    #[test]
    fn end_of_input_after_a_partial_line_that_the_shell_took_ends_no_line() {
        let mut line = String::from("echo before");
        line.extend(std::iter::repeat_n(' ', (64 << 10) - line.len()));
        let run = session(vec![
            Wait,
            Input(line.leak()),
            Wait,
            Control(ControlItem::EndOfInput),
            Input("echo after\nexit 37\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (37, "$ before echo after\n$ ", "exit\n")
        );
    }

    /// A hang-up has no effect yet.
    #[test]
    fn a_hang_up_changes_nothing() {
        let run = session(vec![
            Control(ControlItem::HangUp),
            Wait,
            Input("echo still\n"),
            Input("exit\n"),
        ]);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "$ still\n$ ", "exit\n")
        );
    }
}
