//! Finite shell evaluations with separate output streams. A session is one call's shell: nothing
//! it declares outlives it.
use std::{path::Path, sync::Arc};

use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::{
    Shell, SourceInfo,
    openfiles::{OpenFile, OpenFiles},
};

use crate::commands::{CommandDescriptor, CommandInvoker, InvocationCommands};

mod baseline;
mod control;
mod input;
mod interactive;
mod prompt;
mod stateless;

pub(crate) use baseline::fresh_child;
pub use control::ControlItem;
pub use input::SessionInput;
pub use prompt::AgentIdentity;

pub(crate) use stateless::{diagnostic, validate as validate_script};

/// Whether a call may start in `dir`: an absolute path to an existing directory.
///
/// # Errors
/// The reason it cannot, worded like `cd`'s diagnostics and naming `dir`.
pub fn check_working_dir(dir: &str) -> Result<(), String> {
    if dir.contains('\0') {
        return Err("cwd must not contain NUL bytes".into());
    }
    if !Path::new(dir).is_absolute() {
        return Err(format!("cwd {dir}: not an absolute path"));
    }
    match std::fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(format!("cwd {dir}: Not a directory")),
        Err(error) => Err(format!("cwd {dir}: {}", crate::tools::io_message(&error))),
    }
}

/// The result of an evaluated script, with its output collected (see [`Session::run`]).
#[derive(Debug, Default)]
pub struct LineResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: u8,
    pub cwd: String,
}

impl SessionOutput for LineResult {
    async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.stdout.extend(bytes);
        Ok(())
    }

    async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.stderr.extend(bytes);
        Ok(())
    }
}

/// One execution-only shell. All jobs must finish before an invocation returns.
pub struct Session {
    shell: Shell,
    commands: Arc<InvocationCommands>,
    /// Whether a script runs as a `bash -c` string (see [`Self::read_scripts_as_input`]).
    command_string: bool,
    /// How long a call's script may run (see [`Session::set_time_limit`]).
    #[cfg_attr(
        not(target_arch = "wasm32"),
        allow(
            dead_code,
            reason = "only wasm32 runs a call's script as a process to stop"
        )
    )]
    time_limit: Option<std::time::Duration>,
    /// The caller's control items (see [`Session::set_control`]).
    #[cfg_attr(
        not(target_arch = "wasm32"),
        allow(
            dead_code,
            reason = "only wasm32 runs a command as a process to signal"
        )
    )]
    control: Option<futures::stream::LocalBoxStream<'static, ControlItem>>,
    /// The standard input of an interactive session (see [`Session::interact`]).
    input: Option<SessionInput>,
    /// Whether the last line of an interactive session ended its shell.
    ended: bool,
    /// The status that the shell exits with once a line ended it: a cancel that stops the EXIT
    /// trap keeps it.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        allow(
            dead_code,
            reason = "only wasm32 runs the EXIT trap as a process that a cancel stops"
        )
    )]
    exit_status: u8,
    /// Whether the shell's exit at the end of its input writes `exit` first, as bash -i does.
    exit_notice: bool,
    /// The streams an interactive session's descriptors 1 and 2 point at. The session points its
    /// descriptors 0–2 once, so the `exec` redirections of one line stay for the next.
    line_output: Option<LineOutput>,
}

/// Where a run's standard output and standard error go. Natively they are collected in files and
/// written when the run ends; on wasm32 they are read as they are written.
#[cfg(not(target_arch = "wasm32"))]
type LineOutput = (std::fs::File, std::fs::File);
#[cfg(target_arch = "wasm32")]
type LineOutput = (LiveStream, LiveStream);

/// Where a script writes its output, and an interactive session its prompts, as they are written.
/// An error means the reader has gone: the script's later writes to that stream then fail as
/// writes to a closed pipe do.
#[allow(
    async_fn_in_trait,
    reason = "the shell and its callers are single-threaded"
)]
pub trait SessionOutput {
    async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()>;
    async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()>;
}

impl Session {
    /// Construct a native shell using the caller's Tokio runtime.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn new() -> Result<Self, brush_core::Error> {
        Self::build(false).await
    }

    /// Install cooperative execution services before any startup code can execute.
    #[cfg(target_arch = "wasm32")]
    pub async fn new_with_execution_services(
        services: crate::ExecutionServices,
    ) -> Result<Self, brush_core::Error> {
        Self::build(services, false).await
    }

    /// Construct a native interactive shell (see [`Session::interact`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn new_interactive() -> Result<Self, brush_core::Error> {
        // A child shell (`bash -c`) starts from what a shell that is not interactive has.
        Self::build(false).await?;
        Self::build(true).await
    }

    /// Construct an interactive shell with cooperative execution services (see
    /// [`Session::interact`]).
    #[cfg(target_arch = "wasm32")]
    pub async fn new_interactive_with_execution_services(
        services: crate::ExecutionServices,
    ) -> Result<Self, brush_core::Error> {
        // A child shell (`bash -c`) starts from what a shell that is not interactive has.
        Self::build(services, false).await?;
        Self::build(services, true).await
    }

    async fn build(
        #[cfg(target_arch = "wasm32")] services: crate::ExecutionServices,
        interactive: bool,
    ) -> Result<Self, brush_core::Error> {
        // A crashing embedded utility's own panic message must survive the trap that follows it
        // (wasm32-wasip2's panic strategy is `abort`, so nothing after the panic hook runs); see
        // `tools::coreutils::install_panic_hook`.
        #[cfg(target_arch = "wasm32")]
        crate::tools::coreutils::install_panic_hook();
        // `> /dev/stdout` onto a file opens that file again, as on Linux (see `devices`).
        #[cfg(target_arch = "wasm32")]
        brush_core::openfiles::set_reopener(crate::tools::devices::reopen_as);
        let builder = Shell::builder();
        #[cfg(target_arch = "wasm32")]
        let builder = builder.execution_services(services);
        let shell = builder
            // `$0` and `$BASH`: a name `bash -c` and `"$BASH" -c` both resolve to this shell.
            .shell_name("bash".to_owned())
            // Every script is a command string, as with `bash -c`: `$-` includes `c`. An
            // interactive session reads its commands as `bash -i` reads them from a pipe.
            .command_string_mode(!interactive)
            .interactive(interactive)
            .no_editing(true)
            // No profile, rc or history file runs or loads: every shell starts the same way.
            .profile(brush_core::ProfileLoadBehavior::Skip)
            .rc(brush_core::RcLoadBehavior::Skip)
            .default_builtins(BuiltinSet::BashMode)
            .builtins(crate::tools::coreutils::builtins())
            .builtins(crate::tools::texttools::builtins())
            .builtins(crate::tools::which::builtins())
            .builtins(crate::tools::man::builtins())
            .builtins(crate::tools::stat::builtins())
            .builtins(crate::tools::install::builtins())
            .builtins(crate::tools::find::builtins())
            .builtins(crate::tools::xargs::builtins())
            .builtins(crate::tools::timeout::builtins())
            .build()
            .await?;
        let mut session = Self {
            shell,
            commands: Arc::new(InvocationCommands::default()),
            command_string: !interactive,
            time_limit: None,
            control: None,
            input: None,
            ended: false,
            exit_status: 0,
            exit_notice: false,
            line_output: None,
        };
        session.set_identity()?;
        session.enable_stateless_mode();
        if interactive {
            session.enable_interactive_mode()?;
        } else {
            baseline::record(&session.shell);
        }
        for name in ["sh", "bash"] {
            session
                .shell
                .register_builtin(name, crate::tools::sh::registration());
        }
        session
            .shell
            .register_builtin("curl", crate::commands::http_registration());
        session
            .shell
            .register_builtin("wget", crate::commands::http_registration());
        session.declare_programs();
        Ok(session)
    }

    /// The commands that stand for programs a Linux system keeps in `/bin` (see
    /// `tools::programs`): `/bin/cat f` runs `cat` as it would run the file there,
    /// `[ -x /bin/cat ]` holds, and `which cat`, `type cat` and `command -v cat` report
    /// `/bin/cat`.
    fn declare_programs(&mut self) {
        let programs: Vec<_> = self
            .shell
            .builtins()
            .keys()
            .filter_map(|name| Some((name.clone(), crate::tools::programs::kind(name)?)))
            .collect();
        self.shell.set_programs(programs);
    }

    /// Give the shell the identity bash would have for a user with no passwd entry. An agent has
    /// no user or parent process, so UID, EUID and PPID are fixed, unprivileged numbers; SHELL is
    /// bash's fallback for such a user. OSTYPE and MACHTYPE name Linux.
    fn set_identity(&mut self) -> Result<(), brush_core::Error> {
        use brush_core::{ShellValue, ShellVariable};
        for (name, value) in [("UID", "1000"), ("EUID", "1000"), ("PPID", "1")] {
            let mut var = ShellVariable::new(ShellValue::String(value.to_owned()));
            var.treat_as_integer().set_readonly();
            self.shell.env_mut().set_global(name, var)?;
        }
        if !self.shell.env().is_set("SHELL") {
            let var = ShellVariable::new(ShellValue::String("/bin/sh".to_owned()));
            self.shell.env_mut().set_global("SHELL", var)?;
        }
        // The embedded coreutils (`cut -c`, `expr length`/`substr`/`index`, `paste`, `fold -b`,
        // `ls`'s quoting, `md5sum -c`) each decide, once per invocation, whether to treat text
        // as UTF-8 or as single-byte "C" data, by reading `LC_ALL`/`LC_CTYPE`/`LANG` from their
        // own process environment (`uucore::i18n`). `coreutils::ProcessEnv` rebuilds that
        // environment from scratch before every embedded utility call, from this shell's own
        // *exported* variables (`exported_env`) — so a raw `std::env::set_var` here, before
        // `ProcessEnv` exists, is wiped before the first utility ever runs (confirmed: it
        // worked until the environment-per-call rework landed, then `expr length`/`md5sum -c`
        // silently went back to single-byte "C"). Setting it as an exported shell variable
        // instead flows through that same rebuild, and a script's own `export LC_ALL=...`
        // naturally overrides it (the two ways of setting a shell variable of the same name).
        if !self.shell.env().is_set("LC_ALL")
            && !self.shell.env().is_set("LC_CTYPE")
            && !self.shell.env().is_set("LANG")
        {
            let mut var = ShellVariable::new(ShellValue::String("C.UTF-8".to_owned()));
            var.export();
            self.shell.env_mut().set_global("LC_ALL", var)?;
        }
        // The shell and its commands behave as bash and its tools do on Linux, so a script that
        // branches on $OSTYPE takes its Linux path. The machine is honestly wasm32 (HOSTTYPE).
        const MACHTYPE: &str = "wasm32-unknown-linux-musl";
        for (name, value) in [("OSTYPE", "linux-musl"), ("MACHTYPE", MACHTYPE)] {
            let var = ShellVariable::new(ShellValue::String(value.to_owned()));
            self.shell.env_mut().set_global(name, var)?;
        }
        // BASH_VERSINFO[5] is the machine type too, and stays readonly.
        if let Some((_, var)) = self.shell.env().get("BASH_VERSINFO") {
            let mut values = var.value().element_values(&self.shell);
            if let Some(machine) = values.get_mut(5) {
                MACHTYPE.clone_into(machine);
                let values: Vec<&str> = values.iter().map(String::as_str).collect();
                let mut var = ShellVariable::new(ShellValue::indexed_array_from_strs(&values));
                var.set_readonly();
                self.shell.env_mut().set_global("BASH_VERSINFO", var)?;
            }
        }
        Ok(())
    }

    /// Register available commands; local builtins and existing names take precedence.
    /// Returns the names that were shadowed. Invalid names reject registration atomically.
    pub fn register_commands(
        &mut self,
        descriptors: Vec<CommandDescriptor>,
        invoker: Arc<dyn CommandInvoker>,
    ) -> Result<Vec<String>, String> {
        for descriptor in &descriptors {
            if descriptor.name.is_empty()
                || descriptor
                    .name
                    .chars()
                    .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
            {
                return Err(format!("invalid command name {:?}", descriptor.name));
            }
        }
        let mut commands = (*self.commands).clone();
        let mut shadowed = Vec::new();
        for descriptor in descriptors {
            if matches!(
                descriptor.name.as_str(),
                "if" | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "case"
                    | "esac"
                    | "for"
                    | "select"
                    | "while"
                    | "until"
                    | "do"
                    | "done"
                    | "in"
                    | "function"
                    | "time"
                    | "coproc"
            ) || commands.contains(&descriptor.name)
            {
                shadowed.push(descriptor.name);
                continue;
            }
            // `bash` stays the local shell command; it hands `bash run …` to the bound tool.
            if crate::tools::sh::FORWARDS_TO_TOOL.contains(&descriptor.name.as_str()) {
                commands.insert(descriptor, invoker.clone());
                continue;
            }
            if self.shell.builtins().contains_key(&descriptor.name) {
                shadowed.push(descriptor.name);
                continue;
            }
            self.shell
                .register_builtin(descriptor.name.clone(), crate::commands::registration());
            commands.insert(descriptor, invoker.clone());
        }
        self.commands = Arc::new(commands);
        self.declare_programs();
        Ok(shadowed)
    }

    /// Register a raw local builtin for acceptance fixtures.
    #[cfg(feature = "test-support")]
    pub fn register_test_builtin(
        &mut self,
        name: &str,
        registration: brush_core::builtins::Registration<
            brush_core::extensions::DefaultShellExtensions,
        >,
    ) {
        self.shell.register_builtin(name, registration);
        self.declare_programs();
    }

    /// Stops the script once `limit` has passed, as `timeout(1)` stops a command: TERM to the
    /// script and everything it started, KILL a second later; the call then returns with status
    /// 124 and `bash: the call exceeded its N s time limit` on stderr. The script's leftover jobs
    /// are stopped as at any other end. Without a limit a call runs until its script ends.
    pub fn set_time_limit(&mut self, limit: std::time::Duration) {
        self.time_limit = Some(limit);
    }

    /// Acts on a call's control items while its script runs, as a terminal acts on Ctrl+C.
    /// `cancel` sends INT to the script and everything it started, as Ctrl+C does: a script
    /// without an INT trap ends with status 130, and one with a trap runs it and goes on. A call
    /// reads no input, so `end-of-input` changes nothing. Without control items nothing but the
    /// time limit stops a script. A session takes its control items through its input instead,
    /// in order with the bytes (see [`SessionInput::control`]).
    pub fn set_control(&mut self, items: impl futures::Stream<Item = ControlItem> + 'static) {
        self.control = Some(Box::pin(items));
    }

    /// Sets `$0`, as `bash -c SCRIPT NAME` does.
    pub fn set_shell_name(&mut self, name: &str) {
        self.shell.set_shell_name(name);
    }

    /// Runs scripts as bash runs one it reads from standard input or a file, rather than as a
    /// `bash -c` string: its last command naming a program then runs as a child of the shell,
    /// not in its place, so the program sees the shell's own `SHLVL`.
    pub const fn read_scripts_as_input(&mut self) {
        self.command_string = false;
    }

    pub fn cwd(&self) -> &Path {
        self.shell.working_dir()
    }

    /// Continues a session's process numbering (`$$` and the next job number).
    pub fn seed_process_ids(&mut self, shell_pid: i32, next_pid: i32) {
        self.shell.processes().seed(shell_pid, next_pid);
    }

    /// Start the shell in `dir`, as if it had been launched there: `PWD` names it, and `OLDPWD`
    /// keeps what a new shell has, since no `cd` happened.
    ///
    /// # Errors
    /// The reason `dir` cannot be a starting directory, as [`check_working_dir`] words it.
    pub fn set_working_dir(&mut self, dir: &str) -> Result<(), String> {
        check_working_dir(dir)?;
        let oldpwd = self.shell.env().get("OLDPWD").map(|(_, var)| var.clone());
        self.shell
            .set_working_dir(dir)
            .map_err(|error| format!("cwd {dir}: {error}"))?;
        let restored = match oldpwd {
            Some(var) => self.shell.env_mut().set_global("OLDPWD", var),
            None => self.shell.env_mut().unset_raw("OLDPWD").map(|_| ()),
        };
        restored.map_err(|error| format!("cwd {dir}: {error}"))
    }

    /// [`Self::run_with_output`], with the output collected.
    pub async fn run(&mut self, script: &str) -> LineResult {
        let mut result = LineResult::default();
        result.exit_code = self.run_with_output(script, &mut result).await;
        result.cwd = self.cwd().display().to_string();
        result
    }

    /// Validate finite execution before running any part of a script, then run it, writing its
    /// output to `output` as it is written. Returns its exit status.
    pub async fn run_with_output(&mut self, script: &str, output: &mut impl SessionOutput) -> u8 {
        // Here-documents left open run to the end of the input, with bash's warning.
        let end_line = script.lines().count() + 1;
        let closed = stateless::close_here_documents(script);
        let (script, warnings) = closed.as_ref().map_or((script, ""), |(script, warnings)| {
            (script.as_str(), warnings.as_str())
        });
        let checked = if self.shell.options().interactive {
            stateless::validate_line_with_status(script)
        } else {
            stateless::validate_with_status(script, "-c")
        };
        if let Err((error, status)) = checked {
            log::warn!("refused: {error}");
            self.shell.set_last_exit_status(status);
            // Bash warns as it reads the here-document, before it reaches a syntax error.
            let mut stderr = stateless::diagnostic("bash", warnings);
            if closed.is_some() {
                stderr.push_str(&stateless::diagnostic(
                    "bash",
                    &stateless::within_script(&error, end_line),
                ));
            } else {
                stderr.push_str(&stateless::diagnostic("bash", &error));
            }
            if self.input.is_some() {
                return self
                    .execute_program(
                        Work::Refused {
                            diagnostic: &stderr,
                            status,
                        },
                        output,
                    )
                    .await;
            }
            if let Err(error) = output.stderr(stderr.into_bytes()).await {
                log::warn!("stderr: {error}");
            }
            return status;
        }
        self.execute_program(
            Work::Script {
                script,
                here_document_warnings: warnings,
            },
            output,
        )
        .await
    }

    /// Expands `PS1`, or `PS2` when `continuation`, into `prompt` as a run of the shell, so what
    /// stops a command (a hang-up of the session's input, or a cancel) also stops a command that
    /// the prompt runs. What that run writes goes to `output`. `$?` stays as it was.
    pub(super) async fn expand_prompt(
        &mut self,
        continuation: bool,
        prompt: &mut String,
        output: &mut impl SessionOutput,
    ) -> u8 {
        self.execute_program(
            Work::Prompt {
                continuation,
                prompt,
            },
            output,
        )
        .await
    }

    /// Does what one run of the shell does.
    async fn perform(
        &mut self,
        work: Work<'_>,
        params: &brush_core::ExecutionParameters,
    ) -> Result<brush_core::ExecutionResult, brush_core::Error> {
        match work {
            Work::Script {
                script,
                here_document_warnings,
            } => self.evaluate(script, here_document_warnings, params).await,
            Work::Prompt {
                continuation,
                prompt,
            } => {
                let status = self.shell.last_exit_status();
                let expanded = if continuation {
                    self.shell.compose_continuation_prompt().await
                } else {
                    self.shell.compose_prompt().await
                };
                *prompt = expanded.unwrap_or_default();
                Ok(brush_core::ExecutionResult::new(status))
            }
            Work::Refused { diagnostic, status } => {
                use std::io::Write as _;
                let _ = params.stderr(&self.shell).write_all(diagnostic.as_bytes());
                Ok(brush_core::ExecutionResult::new(status))
            }
            Work::Cancelled => {
                use std::io::Write as _;
                let _ = params.stderr(&self.shell).write_all(b"\n");
                Ok(brush_core::ExecutionResult::new(130))
            }
        }
    }

    async fn evaluate(
        &mut self,
        script: &str,
        here_document_warnings: &str,
        params: &brush_core::ExecutionParameters,
    ) -> Result<brush_core::ExecutionResult, brush_core::Error> {
        if self.shell.options().interactive {
            return self
                .evaluate_line(script, here_document_warnings, params)
                .await;
        }
        // The script runs as `bash -c` would: in a command-string frame, which is where LINENO,
        // the call stack and `$-`'s `c` come from.
        self.shell.start_command_string_mode();
        let result = if here_document_warnings.is_empty() {
            // As in `bash -c`, a last command naming a program runs in place of the shell.
            if self.command_string {
                self.shell.exec_last_command();
            }
            self.shell
                .run_string(script.to_owned(), &SourceInfo::from("bash-tool"), params)
                .await
        } else {
            self.run_warning_of_here_documents(script, here_document_warnings, params)
                .await
        };
        let _ = self.shell.end_command_string_mode();
        // The script's end, or its `exit`, runs the EXIT trap, as `bash -c` does; an `exit`
        // inside the trap sets the final status.
        self.shell.exit_with_trap(result).await
    }

    /// Run a script whose last command holds here-documents that run to its end, printing
    /// bash's `warnings` for them where bash does. Bash reads a `-c` script a command at a time and
    /// warns as it reads the here-documents, so the commands before theirs have run and printed
    /// by then, and an `exit` among them means no warning.
    async fn run_warning_of_here_documents(
        &mut self,
        script: &str,
        warnings: &str,
        params: &brush_core::ExecutionParameters,
    ) -> Result<brush_core::ExecutionResult, brush_core::Error> {
        let Ok(mut program) = self.shell.parse_string(script) else {
            // A script that does not parse was refused before it got here.
            self.write_stderr(params, warnings);
            return self
                .shell
                .run_string(script.to_owned(), &SourceInfo::from("bash-tool"), params)
                .await;
        };
        let last = program
            .complete_commands
            .split_off(program.complete_commands.len().saturating_sub(1));
        if !program.complete_commands.is_empty() {
            let result = self.run_parsed_program(program, params).await;
            if !result.is_normal_flow() {
                return Ok(result);
            }
        }
        self.write_stderr(params, warnings);
        Ok(self
            .run_parsed_program(
                brush_parser::ast::Program {
                    complete_commands: last,
                },
                params,
            )
            .await)
    }

    /// Run a parsed program as `run_string` runs one: an error is reported and ends it.
    async fn run_parsed_program(
        &mut self,
        program: brush_parser::ast::Program,
        params: &brush_core::ExecutionParameters,
    ) -> brush_core::ExecutionResult {
        match self.shell.run_program(program, params).await {
            Ok(result) => result,
            Err(error) => {
                let _ = self
                    .shell
                    .display_error(&mut params.stderr(&self.shell), &error);
                let result = error.into_result(&self.shell);
                self.shell.set_last_exit_status(result.exit_code.into());
                result
            }
        }
    }

    /// Write bash's diagnostic `lines` to the run's standard error.
    fn write_stderr(&self, params: &brush_core::ExecutionParameters, lines: &str) {
        use std::io::Write as _;
        let _ = params
            .stderr(&self.shell)
            .write_all(stateless::diagnostic("bash", lines).as_bytes());
    }

    /// Point the shell's own descriptors 0–2 at this run's streams. A call does this for each
    /// run; an interactive session does it once (see [`Self::line_output`]).
    ///
    /// They go in the shell's open files, not in the run's `ExecutionParameters`: a command
    /// looks up a descriptor in its parameters before the shell's table, and `exec 2>&1`
    /// updates only the shell's table. Descriptors set on the parameters would hide every
    /// `exec` redirection from the commands that follow it.
    fn install_stdio(&mut self, stdin: OpenFile, stdout: OpenFile, stderr: OpenFile) {
        self.shell.replace_open_files(
            [
                (OpenFiles::STDIN_FD, stdin),
                (OpenFiles::STDOUT_FD, stdout),
                (OpenFiles::STDERR_FD, stderr),
            ]
            .into_iter(),
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn execute_program(&mut self, work: Work<'_>, output: &mut impl SessionOutput) -> u8 {
        use std::io::{Read, Seek, SeekFrom};
        let prompt = matches!(work, Work::Prompt { .. })
            .then(|| self.input.clone())
            .flatten();
        if let Some(input) = &prompt {
            input.prompt_started();
        }
        let captured = async {
            let (mut stdout, mut stderr) = match &self.line_output {
                Some((stdout, stderr)) => (stdout.try_clone()?, stderr.try_clone()?),
                None => {
                    let stdout = tempfile::tempfile()?;
                    let stderr = tempfile::tempfile()?;
                    let stdin = match &self.input {
                        Some(input) => input.open_file(),
                        None => OpenFile::from(tempfile::tempfile()?),
                    };
                    self.install_stdio(
                        stdin,
                        OpenFile::from(stdout.try_clone()?),
                        OpenFile::from(stderr.try_clone()?),
                    );
                    if self.input.is_some() {
                        self.line_output = Some((stdout.try_clone()?, stderr.try_clone()?));
                    }
                    (stdout, stderr)
                }
            };
            let mut params = self.shell.default_exec_params();
            params.set_context(self.commands.clone());
            let result = self.perform(work, &params).await;
            drop(params);
            let mut out = Vec::new();
            let mut err = Vec::new();
            for (file, bytes) in [(&mut stdout, &mut out), (&mut stderr, &mut err)] {
                file.seek(SeekFrom::Start(0))?;
                file.read_to_end(bytes)?;
                file.set_len(0)?;
                file.seek(SeekFrom::Start(0))?;
            }
            Ok::<_, std::io::Error>((result, out, err))
        }
        .await;
        // The prompt's run has ended: a cancel from now on finds the prompt, though its output
        // still waits for the caller.
        if let Some(input) = &prompt {
            input.prompt_ended();
        }
        let (result, out, mut err) = match captured {
            Ok(captured) => captured,
            Err(error) => (Err(error.into()), Vec::new(), Vec::new()),
        };
        let exit_code = self.finish(result, &mut err);
        // Natively the output comes once the script has ended.
        if let Err(error) = output.stdout(out).await {
            log::warn!("stdout: {error}");
        }
        if let Err(error) = output.stderr(err).await {
            log::warn!("stderr: {error}");
        }
        exit_code
    }

    #[cfg(target_arch = "wasm32")]
    async fn execute_program(&mut self, work: Work<'_>, output: &mut impl SessionOutput) -> u8 {
        let (stdout, stderr) = self.line_streams();
        let prompt = matches!(work, Work::Prompt { .. })
            .then(|| self.input.clone())
            .flatten();
        if let Some(input) = &prompt {
            input.prompt_started();
        }
        let run = async {
            let exit_code = self.execute_live(work, &stdout, &stderr).await;
            // The prompt's run has ended: a cancel from now on finds the prompt, though its
            // output still waits for the caller.
            if let Some(input) = &prompt {
                input.prompt_ended();
            }
            exit_code
        };
        let (exit_code, ()) = futures::join!(run, forward(&stdout, &stderr, output));
        exit_code
    }

    /// The streams this run's descriptors 1 and 2 point at. A call gets new ones for each run. An
    /// interactive session points its descriptors 0–2 at one pair once (see
    /// [`Self::line_output`]) and opens the pair again for each line.
    #[cfg(target_arch = "wasm32")]
    fn line_streams(&mut self) -> LineOutput {
        if let Some((stdout, stderr)) = &self.line_output {
            stdout.reopen();
            stderr.reopen();
            return (stdout.clone(), stderr.clone());
        }
        let output = (LiveStream::default(), LiveStream::default());
        // A script reads empty input; a session's command reads the session's input.
        let stdin = self.input.as_ref().map_or_else(
            || brush_core::openfiles::from_bytes(Vec::new()),
            SessionInput::open_file,
        );
        self.install_stdio(
            stdin,
            OpenFile::Stream(Box::new(output.0.clone())),
            OpenFile::Stream(Box::new(output.1.clone())),
        );
        if self.input.is_some() {
            self.line_output = Some(output.clone());
        }
        output
    }

    /// Does `work`, whose descriptors 1 and 2 point at `stdout` and `stderr`, then writes the
    /// notes on how it ended to `stderr` and ends both streams.
    #[cfg(target_arch = "wasm32")]
    async fn execute_live(
        &mut self,
        work: Work<'_>,
        stdout: &LiveStream,
        stderr: &LiveStream,
    ) -> u8 {
        let mut params = self.shell.default_exec_params();
        params.set_context(self.commands.clone());
        // The script runs as process `$$`, so `kill $$` reaches it. Its background jobs run in
        // the call's job scope, apart from it: a job outlives the subshell, stage or child shell
        // that started it, and a signal that ends the script leaves its jobs to be stopped below.
        let table = self.shell.processes().clone();
        let services = self.shell.execution_services();
        let jobs = brush_core::execution::process::JobScope::new(&table);
        let dispositions =
            brush_core::execution::process::Dispositions::from_traps(self.shell.traps());
        let completed = std::cell::Cell::new(false);
        let prompt = matches!(work, Work::Prompt { .. });
        let time_limit = self.time_limit;
        // Taken before the script borrows the session for as long as it runs.
        let control = self.control.take();
        // A session's input that hangs up stops the command that runs, as a terminal's hang-up
        // does; the shell's own exit, which runs its EXIT trap, is not stopped.
        let hang_up = self.input.as_ref().filter(|_| !self.ended).map(
            |input| -> futures::future::LocalBoxFuture<'static, ()> {
                Box::pin(input.clone().hang_up_seen())
            },
        );
        // Registered before its first turn, so a cancel that is already there ends it.
        let process = brush_core::execution::process::NumberedProcess::register(
            &table,
            table.shell_pid(),
            dispositions,
        );
        // A session's shell ignores TERM and QUIT for itself, as an interactive bash does; the
        // commands it runs keep the default.
        let interactive = self.input.is_some();
        let process = if interactive {
            use brush_core::execution::process::signals;
            process.ignoring_for_itself(&[signals::TERM, signals::QUIT])
        } else {
            process
        };
        let script = async {
            let result = process
                .run(async {
                    let result = self.perform(work, &params).await;
                    completed.set(true);
                    result
                })
                .await;
            if !completed.get() {
                let signal = result
                    .as_ref()
                    .ok()
                    .and_then(|result| result.terminating_signal);
                // When the session's input hung up as well, a shell that is not exiting ends as on
                // a hang-up below, and its EXIT trap runs, as in bash.
                let hung_up = !self.ended && self.input.as_ref().is_some_and(SessionInput::hung_up);
                if interactive
                    && signal == Some(brush_core::execution::process::signals::INT)
                    && !hung_up
                {
                    // INT ends the command line of an interactive bash, not the shell: no EXIT
                    // trap, and the shell starts a new line with nothing of the stopped line left
                    // behind, such as the options that `local -` saved or an enclosing loop.
                    self.shell.return_to_top_level();
                    // A cancel that stops a prompt's expansion drops the unfinished command, as
                    // in bash: the line reader writes the newline and sets `$?` (see
                    // `SessionInput::prompt_stopped`).
                    if prompt
                        && self
                            .input
                            .as_ref()
                            .is_some_and(SessionInput::prompt_stopped)
                    {
                        return result;
                    }
                    use std::io::Write as _;
                    let _ = params.stderr(&self.shell).write_all(b"\n");
                    // INT that stops the EXIT trap ends the shell with the status it exits with,
                    // as in bash.
                    if self.ended {
                        return Ok(brush_core::ExecutionResult::new(self.exit_status));
                    }
                    return result;
                }
                // A signal ended the script before it finished: its EXIT trap still runs, as in
                // bash, unless the signal came while the shell was exiting, and a session's shell
                // has ended.
                if !self.ended {
                    self.shell.exit_trap_after_signal(&result, &params).await;
                }
                if interactive {
                    self.ended = true;
                }
            }
            result
        };
        let followed = table.clone();
        let script = async {
            let Some(items) = control else {
                return script.await;
            };
            // The control items are polled first, so a cancel that is already there reaches the
            // script before its first turn.
            let follow = control::follow(items, followed);
            match futures::future::select(std::pin::pin!(follow), std::pin::pin!(script)).await {
                futures::future::Either::Left((never, _)) => match never {},
                futures::future::Either::Right((result, _)) => result,
            }
        };
        let stopped = std::cell::Cell::new(None);
        let result = match (time_limit, hang_up) {
            (None, None) => script.await,
            (limit, hang_up) => {
                let watchdog = stop_when_due(&table, services, limit, hang_up, &stopped);
                // The watchdog is polled first, so its waits start before anything the script
                // does. Once one is due, the script is stopped before it runs further, live
                // and on replay alike.
                match futures::future::select(std::pin::pin!(watchdog), std::pin::pin!(script))
                    .await
                {
                    // The script outlived its KILL and is abandoned; its status is set below.
                    futures::future::Either::Left(((), _)) => {
                        Ok(brush_core::ExecutionResult::new(TIMED_OUT))
                    }
                    futures::future::Either::Right((result, _)) => result,
                }
            }
        };
        let result = match stopped.get() {
            Some(Stop::TimeLimit) => {
                let seconds = time_limit.unwrap_or_default().as_secs_f64();
                log::warn!("the call exceeded its {seconds} s time limit");
                Ok(brush_core::ExecutionResult::new(TIMED_OUT))
            }
            // A shell that traps HUP outlives the hang-up and ends at the end of its input.
            Some(Stop::HangUp) if completed.get() => {
                log::info!("the session's input hung up");
                result
            }
            Some(Stop::HangUp) => {
                log::info!("the session's input hung up");
                self.ended = true;
                Ok(brush_core::ExecutionResult::new(HUNG_UP))
            }
            None => result,
        };
        // The shell's descriptors close as it exits, so an output process substitution it made
        // one of them (`exec > >(tee log)`) sees the end of its input and finishes. An
        // interactive session keeps them from one line to the next until its shell exits.
        if self.input.is_none() || self.ended {
            self.shell.replace_open_files(std::iter::empty());
        }
        let notes = self.stop_leftover_jobs().await;
        jobs.cancel_and_join().await;
        drop(params);
        let mut notes_text = Vec::new();
        if stopped.get() == Some(Stop::TimeLimit) {
            let seconds = time_limit.unwrap_or_default().as_secs_f64();
            notes_text.extend_from_slice(
                format!("bash: the call exceeded its {seconds} s time limit\n").as_bytes(),
            );
        }
        for note in notes {
            notes_text.extend_from_slice(note.as_bytes());
        }
        let exit_code = self.finish(result, &mut notes_text);
        stderr.append(&notes_text);
        stdout.end();
        stderr.end();
        exit_code
    }

    /// HUP every job still running, give handlers up to one second on the durable clock, then
    /// KILL the rest. That is every job of the call, wherever it started: in this shell (listed
    /// or disowned), or in a subshell or child shell that has since ended. Each is reported on
    /// one line: `hangup` if it ended during the grace period, `killed` if it needed KILL. A job
    /// this shell started keeps its job number.
    ///
    /// The grace is one timer, raced against the jobs ending.
    #[cfg(target_arch = "wasm32")]
    async fn stop_leftover_jobs(&mut self) -> Vec<String> {
        use brush_core::execution::process::{self, signals};
        let table = self.shell.processes().clone();
        let services = self.shell.execution_services();
        // Let the jobs settle before anything is stopped, so only jobs still running are
        // reported: an output process substitution ends once its input has closed; a job not
        // yet started begins, as a process bash starts runs at once (and installs its traps); a
        // job a signal has already ended (by `kill 0`, say) exits, as bash's does at once.
        for _ in 0..SETTLE_TURNS {
            if !table.running_job_entries().iter().any(|job| {
                job.substitution
                    || !process::process_started(&table, job.pid)
                    || process::process_terminating(&table, job.pid)
            }) {
                break;
            }
            (services.yield_now)().await;
        }
        let running = table.running_job_entries();
        for job in &running {
            process::signal_process_group(&table, job.pid, signals::HUP);
        }
        let mut remaining: Vec<i32> = running.iter().map(|job| job.pid).collect();
        let mut grace = None;
        loop {
            remaining.retain(|pid| process::process_exists(&table, *pid));
            if remaining.is_empty() {
                break;
            }
            let grace =
                grace.get_or_insert_with(|| (services.sleep)(std::time::Duration::from_secs(1)));
            let next_exit = futures::future::select_all(
                remaining
                    .iter()
                    .map(|pid| Box::pin(process::process_exited(&table, *pid))),
            );
            if let futures::future::Either::Right(_) =
                futures::future::select(next_exit, grace.as_mut()).await
            {
                break;
            }
        }
        let mut notes = Vec::new();
        for job in running {
            let how = if process::process_exists(&table, job.pid) {
                process::signal_process_group(&table, job.pid, signals::KILL);
                "killed"
            } else {
                "hangup"
            };
            let number = self
                .shell
                .jobs()
                .jobs
                .iter()
                .chain(self.shell.jobs().disowned())
                .find(|listed| listed.leader() == Some(job.pid))
                .map(|listed| format!("[{}] ", listed.id))
                .unwrap_or_default();
            let note = format!(
                "stopped job {number}(pid {}, {how}): {}",
                job.shown,
                one_line(&job.command)
            );
            log::warn!("{note}");
            notes.push(format!("bash: {note}\n"));
        }
        for job in &mut self.shell.jobs_mut().jobs {
            let _ = job.wait().await;
        }
        notes
    }

    /// The script's exit status, after its error, if any, is reported on `stderr`.
    fn finish(
        &mut self,
        result: Result<brush_core::ExecutionResult, brush_core::Error>,
        stderr: &mut Vec<u8>,
    ) -> u8 {
        let exit_code = match result {
            Ok(result) => result.exit_code.into(),
            Err(error) => {
                log::error!("{error}");
                stderr.extend_from_slice(format!("bash: {error}\n").as_bytes());
                brush_core::ExecutionExitCode::from(&error).into()
            }
        };
        self.shell.set_last_exit_status(exit_code);
        exit_code
    }
}

/// What one run of the shell does.
enum Work<'a> {
    /// A script, with bash's warnings for its here-documents that run to its end.
    Script {
        script: &'a str,
        here_document_warnings: &'a str,
    },
    /// The expansion of `PS1`, or of `PS2` when `continuation`, into `prompt`.
    Prompt {
        continuation: bool,
        prompt: &'a mut String,
    },
    /// A session's line that validation refused: its diagnostic goes to the shell's descriptor
    /// 2, which `exec 2>&1` may have moved, as in bash, and `$?` becomes `status`.
    Refused { diagnostic: &'a str, status: u8 },
    /// A cancel that dropped the unfinished command of a session's line reader: a newline goes
    /// to the shell's descriptor 2, as bash starts a new line after `^C`, and `$?` becomes 130.
    Cancelled,
}

/// The status of a session whose input hung up: a shell that SIGHUP ended.
const HUNG_UP: u8 = 128 + 1;

/// A call stopped at its time limit ends with this status, as a command `timeout(1)` stopped
/// does.
#[cfg(target_arch = "wasm32")]
const TIMED_OUT: u8 = 124;

/// Why the watchdog stopped the script.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    TimeLimit,
    HangUp,
}

/// Waits for the time limit or the hang-up of a session's input, then stops the script (process
/// `$$`) and every process it started: TERM for the limit as `timeout(1)` does, HUP for a
/// hang-up as a terminal does, and KILL a second later. A script that still runs a second after
/// that (its EXIT trap, which runs after the signal) is abandoned when this ends. The limit's
/// timer is created first, then the hang-up is polled; each second of grace is a timer created
/// only once the wait before it has ended.
#[cfg(target_arch = "wasm32")]
async fn stop_when_due(
    table: &brush_core::process_table::ProcessTable,
    services: crate::ExecutionServices,
    limit: Option<std::time::Duration>,
    hang_up: Option<futures::future::LocalBoxFuture<'static, ()>>,
    stopped: &std::cell::Cell<Option<Stop>>,
) {
    use brush_core::execution::process::{self, signals};
    use futures::future::Either;
    let timer = async {
        match limit {
            Some(limit) => (services.sleep)(limit).await,
            None => std::future::pending().await,
        }
    };
    let hang_up = async {
        match hang_up {
            Some(hang_up) => hang_up.await,
            None => std::future::pending().await,
        }
    };
    let cause = match futures::future::select(std::pin::pin!(timer), std::pin::pin!(hang_up)).await
    {
        Either::Left(_) => Stop::TimeLimit,
        Either::Right(_) => Stop::HangUp,
    };
    stopped.set(Some(cause));
    let signal = match cause {
        Stop::TimeLimit => signals::TERM,
        Stop::HangUp => signals::HUP,
    };
    // A time limit stops a session's shell too, which otherwise ignores TERM for itself.
    if cause == Stop::TimeLimit {
        process::stop_ignoring_for_itself(table, table.shell_pid());
    }
    process::signal_process_group(table, table.shell_pid(), signal);
    (services.sleep)(std::time::Duration::from_secs(1)).await;
    process::signal_process_group(table, table.shell_pid(), signals::KILL);
    (services.sleep)(std::time::Duration::from_secs(1)).await;
}

/// Turns the jobs get to settle once the script has ended, before the rest are stopped.
#[cfg(target_arch = "wasm32")]
const SETTLE_TURNS: usize = 64;

/// A command's text on one line: each line trimmed, joined by spaces.
#[cfg(target_arch = "wasm32")]
fn one_line(command: &str) -> String {
    command
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// How many bytes a script may write ahead of its reader on one stream before its writes wait,
/// and the most bytes the session gives its output in one write: the host refuses a write past
/// the limit of its queue.
const LIVE_CAPACITY: usize = 64 << 10;

/// What a [`LiveStream`] and its clones share with the reader that forwards their bytes.
#[cfg(target_arch = "wasm32")]
#[derive(Default)]
struct Live {
    /// Bytes written; the reader has taken the first `taken` of them.
    bytes: Vec<u8>,
    taken: usize,
    /// Whether the reader has gone: writes then fail as writes to a closed pipe do.
    closed: bool,
    /// Whether the script has ended: once no bytes wait, the reader stops.
    ended: bool,
    reader: Option<std::task::Waker>,
    writers: Vec<std::task::Waker>,
}

#[cfg(target_arch = "wasm32")]
impl Live {
    /// How many bytes wait for the reader.
    fn waiting(&self) -> usize {
        self.bytes.len() - self.taken
    }
}

/// One of a script's output streams, read as it is written (see [`forward`]). A writer that gets
/// ahead of the reader by [`LIVE_CAPACITY`] waits; a synchronous write cannot wait, so it is kept
/// past the capacity, up to [`brush_core::openfiles::MAX_SUBSTITUTION_BYTES`] in all, as a pipe
/// keeps it.
#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
struct LiveStream {
    shared: Arc<std::sync::Mutex<Live>>,
    /// Whether a write the reader refuses sends SIGPIPE to the writer.
    sigpipe: bool,
}

#[cfg(target_arch = "wasm32")]
impl Default for LiveStream {
    fn default() -> Self {
        Self {
            shared: Arc::default(),
            sigpipe: true,
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl LiveStream {
    fn lock(&self) -> std::sync::MutexGuard<'_, Live> {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_with_waker(
        &self,
        bytes: &[u8],
        waker: Option<&std::task::Waker>,
    ) -> std::task::Poll<std::io::Result<usize>> {
        use std::task::Poll;
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut live = self.lock();
        if live.closed {
            drop(live);
            if self.sigpipe {
                brush_core::execution::process::record_broken_pipe();
            }
            return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        let mut count = bytes
            .len()
            .min(LIVE_CAPACITY.saturating_sub(live.waiting()));
        if count == 0 {
            if let Some(waker) = waker {
                live.writers.push(waker.clone());
                return Poll::Pending;
            }
            let limit = brush_core::openfiles::MAX_SUBSTITUTION_BYTES;
            count = bytes.len().min(limit.saturating_sub(live.waiting()));
            if count == 0 {
                return Poll::Ready(Err(std::io::Error::other(format!(
                    "synchronous output over {} MiB is unsupported in bash-tool",
                    limit >> 20
                ))));
            }
        }
        live.bytes.extend_from_slice(&bytes[..count]);
        let reader = live.reader.take();
        drop(live);
        if let Some(reader) = reader {
            reader.wake();
        }
        Poll::Ready(Ok(count))
    }

    /// Adds `bytes` whatever the capacity, for the notes written once the script has ended.
    fn append(&self, bytes: &[u8]) {
        let mut live = self.lock();
        if !live.closed {
            live.bytes.extend_from_slice(bytes);
        }
        let reader = live.reader.take();
        drop(live);
        if let Some(reader) = reader {
            reader.wake();
        }
    }

    /// Opens the stream again after [`Self::end`], for the next line of an interactive session.
    /// The reader then also takes what was written between the two lines.
    fn reopen(&self) {
        self.lock().ended = false;
    }

    /// Marks the end of the script's writes: the reader stops once it has taken the rest.
    fn end(&self) {
        let mut live = self.lock();
        live.ended = true;
        let reader = live.reader.take();
        drop(live);
        if let Some(reader) = reader {
            reader.wake();
        }
    }

    /// The next of the bytes written so far, at most [`LIVE_CAPACITY`] of them, `Some(empty)`
    /// when there are none yet, or `None` once the script has ended and every byte was taken.
    /// With no bytes yet, `waker` is woken by the next write or the end.
    fn take(&self, waker: &std::task::Waker) -> Option<Vec<u8>> {
        let mut live = self.lock();
        if live.waiting() == 0 {
            if live.ended {
                return None;
            }
            live.reader = Some(waker.clone());
            return Some(Vec::new());
        }
        let start = live.taken;
        let end = live.bytes.len().min(start + LIVE_CAPACITY);
        let bytes = if end == live.bytes.len() {
            live.taken = 0;
            let mut bytes = std::mem::take(&mut live.bytes);
            bytes.drain(..start);
            bytes
        } else {
            let bytes = live.bytes[start..end].to_vec();
            live.taken = end;
            // Once the bytes taken are as many as the rest, moving the rest costs no more than
            // taking them did.
            if 2 * end >= live.bytes.len() {
                live.bytes.drain(..end);
                live.taken = 0;
            }
            bytes
        };
        // A writer waits for room, so it is woken once there is some.
        let writers = if live.waiting() < LIVE_CAPACITY {
            std::mem::take(&mut live.writers)
        } else {
            Vec::new()
        };
        drop(live);
        for writer in writers {
            writer.wake();
        }
        Some(bytes)
    }

    /// The reader has gone: what is waiting is dropped, and every later write fails.
    fn close(&self) {
        let mut live = self.lock();
        live.closed = true;
        live.bytes = Vec::new();
        live.taken = 0;
        let writers = std::mem::take(&mut live.writers);
        drop(live);
        for writer in writers {
            writer.wake();
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl std::io::Read for LiveStream {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
}

#[cfg(target_arch = "wasm32")]
impl std::io::Write for LiveStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self.write_with_waker(bytes, None) {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => unreachable!("synchronous writes do not wait"),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
impl brush_core::openfiles::Stream for LiveStream {
    fn poll_write(
        &mut self,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.write_with_waker(bytes, Some(cx.waker()))
    }
    fn set_broken_pipe_cancellation(&mut self, enabled: bool) {
        self.sigpipe = enabled;
    }
    fn clone_box(&self) -> Box<dyn brush_core::openfiles::Stream> {
        Box::new(self.clone())
    }
    fn target_id(&self) -> Option<usize> {
        Some(Arc::as_ptr(&self.shared).addr())
    }
}

/// Writes what the script writes on `stdout` and `stderr` to `output`, each chunk as it comes,
/// until both streams have ended. A stream whose `output` fails is closed. The streams take turns,
/// so a script that keeps one busy does not hold back the other.
#[cfg(target_arch = "wasm32")]
async fn forward(stdout: &LiveStream, stderr: &LiveStream, output: &mut impl SessionOutput) {
    let streams = [stdout, stderr];
    let mut open = [true, true];
    let mut first = 0;
    while open.iter().any(|open| *open) {
        let (index, bytes) = std::future::poll_fn(|cx| {
            for index in [first, 1 - first] {
                if !open[index] {
                    continue;
                }
                match streams[index].take(cx.waker()) {
                    None => return std::task::Poll::Ready((index, None)),
                    Some(bytes) if !bytes.is_empty() => {
                        return std::task::Poll::Ready((index, Some(bytes)));
                    }
                    Some(_) => {}
                }
            }
            std::task::Poll::Pending
        })
        .await;
        first = 1 - index;
        let Some(bytes) = bytes else {
            open[index] = false;
            continue;
        };
        let written = if index == 0 {
            output.stdout(bytes).await
        } else {
            output.stderr(bytes).await
        };
        if let Err(error) = written {
            log::warn!("{}: {error}", ["stdout", "stderr"][index]);
            streams[index].close();
        }
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod end_of_run_tests {
    use std::{cell::RefCell, time::Duration};

    use futures::{StreamExt, future::LocalBoxFuture};

    use super::{ControlItem, Session};

    thread_local! {
        /// Every durable sleep the shell asked for.
        static SLEEPS: RefCell<Vec<Duration>> = const { RefCell::new(Vec::new()) };
    }

    fn counting_sleep(duration: Duration) -> LocalBoxFuture<'static, ()> {
        SLEEPS.with_borrow_mut(|sleeps| sleeps.push(duration));
        Box::pin(tokio::time::sleep(duration))
    }

    /// Runs `script` in a fresh session; returns its stderr and the sleeps it asked for.
    fn run(script: &str) -> (String, Vec<Duration>) {
        SLEEPS.with_borrow_mut(Vec::clear);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let stderr = runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let services = crate::ExecutionServices {
                sleep: counting_sleep,
                ..crate::ExecutionServices::default()
            };
            let mut session = Session::new_with_execution_services(services)
                .await
                .unwrap();
            let result = session.run(script).await;
            String::from_utf8(result.stderr).unwrap()
        }));
        (stderr, SLEEPS.with_borrow(Clone::clone))
    }

    /// The grace for leftover jobs is one timer, however long their HUP handlers compute.
    #[test]
    fn leftover_jobs_get_one_grace_timer_whatever_their_handlers_do() {
        let (stderr, sleeps) = run(
            "(trap 'for i in $(seq 300); do :; done; exit 0' HUP; while :; do :; done) & echo main",
        );
        assert!(stderr.contains(", hangup): "), "{stderr}");
        assert_eq!(sleeps, [Duration::from_secs(1)]);

        let (stderr, sleeps) = run("trap '' HUP; (while :; do :; done) & echo main");
        assert!(stderr.contains(", killed): "), "{stderr}");
        assert_eq!(sleeps, [Duration::from_secs(1)]);

        // One job ends on HUP after computing while another ignores it.
        let (stderr, sleeps) = run(
            "(trap 'for i in $(seq 300); do :; done; exit 0' HUP; while :; do :; done) & \
             trap '' HUP; (while :; do :; done) & echo main",
        );
        assert!(stderr.contains("[1] (pid 2, hangup): "), "{stderr}");
        assert!(stderr.contains("[2] (pid 3, killed): "), "{stderr}");
        assert_eq!(sleeps, [Duration::from_secs(1)]);

        // No leftover job, no timer.
        let (stderr, sleeps) = run("true & wait; echo main");
        assert_eq!(stderr, "");
        assert!(sleeps.is_empty());
    }

    /// Runs `script` with a time limit; returns its status, stdout, stderr and sleeps.
    fn run_limited(script: &str, limit: Duration) -> (u8, String, String, Vec<Duration>) {
        SLEEPS.with_borrow_mut(Vec::clear);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (code, stdout, stderr) =
            runtime.block_on(tokio::task::LocalSet::new().run_until(async {
                let services = crate::ExecutionServices {
                    sleep: counting_sleep,
                    ..crate::ExecutionServices::default()
                };
                let mut session = Session::new_with_execution_services(services)
                    .await
                    .unwrap();
                session.set_time_limit(limit);
                let result = session.run(script).await;
                (
                    result.exit_code,
                    String::from_utf8(result.stdout).unwrap(),
                    String::from_utf8(result.stderr).unwrap(),
                )
            }));
        (code, stdout, stderr, SLEEPS.with_borrow(Clone::clone))
    }

    const LIMIT: Duration = Duration::from_millis(200);

    /// A script still running at the limit is stopped with TERM, even a loop of commands that
    /// never wait; the call says so and ends with status 124, as `timeout(1)` does.
    #[test]
    fn a_script_past_its_time_limit_is_stopped() {
        for script in [
            "echo start; while :; do x=1; done",
            "echo start; while [[ 1 ]]; do x=$((x+1)); done",
            "echo start; sleep 30",
            "echo start; for ((;;)); do :; done",
        ] {
            let (code, stdout, stderr, sleeps) = run_limited(script, LIMIT);
            assert_eq!(code, 124, "{script}");
            assert_eq!(stdout, "start\n", "{script}");
            assert_eq!(
                stderr, "bash: the call exceeded its 0.2 s time limit\n",
                "{script}"
            );
            // The limit's timer comes first; the second of grace follows the TERM.
            assert_eq!(sleeps.first(), Some(&LIMIT), "{script}");
            assert_eq!(sleeps.last(), Some(&Duration::from_secs(1)), "{script}");
        }
    }

    /// TERM runs the script's handlers; one that ignores TERM is killed a second later, and one
    /// whose EXIT trap never ends is abandoned a second after that.
    #[test]
    fn a_script_that_resists_its_time_limit_is_killed() {
        let (code, stdout, stderr, _) = run_limited(
            "trap 'echo term; exit 3' TERM; trap 'echo exit' EXIT; while :; do :; done",
            LIMIT,
        );
        assert_eq!((code, stdout.as_str()), (124, "term\nexit\n"));
        assert_eq!(stderr, "bash: the call exceeded its 0.2 s time limit\n");

        let (code, _, stderr, sleeps) = run_limited("trap '' TERM; while :; do x=1; done", LIMIT);
        assert_eq!(code, 124);
        assert_eq!(stderr, "bash: the call exceeded its 0.2 s time limit\n");
        assert_eq!(sleeps[..2], [LIMIT, Duration::from_secs(1)]);

        let (code, _, stderr, sleeps) = run_limited(
            "trap 'while :; do x=1; done' EXIT; while :; do :; done",
            LIMIT,
        );
        assert_eq!(code, 124);
        assert_eq!(stderr, "bash: the call exceeded its 0.2 s time limit\n");
        assert_eq!(
            sleeps,
            [LIMIT, Duration::from_secs(1), Duration::from_secs(1)]
        );
    }

    /// A script that ends in time is untouched: its own status, no note, only the limit's timer.
    #[test]
    fn a_script_within_its_time_limit_ends_as_usual() {
        let (code, stdout, stderr, sleeps) = run_limited("echo done; exit 7", LIMIT);
        assert_eq!((code, stdout.as_str(), stderr.as_str()), (7, "done\n", ""));
        assert_eq!(sleeps, [LIMIT]);
    }

    /// What a run with control items returned, and the sleeps it asked for.
    struct Outcome {
        code: u8,
        stdout: String,
        stderr: String,
        cwd: String,
        sleeps: Vec<Duration>,
    }

    /// Runs `script` with the control items `control`, and with a time limit if one is given.
    fn run_controlled(
        script: &str,
        control: impl futures::Stream<Item = ControlItem> + 'static,
        limit: Option<Duration>,
    ) -> Outcome {
        SLEEPS.with_borrow_mut(Vec::clear);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let services = crate::ExecutionServices {
                sleep: counting_sleep,
                ..crate::ExecutionServices::default()
            };
            let mut session = Session::new_with_execution_services(services)
                .await
                .unwrap();
            if let Some(limit) = limit {
                session.set_time_limit(limit);
            }
            session.set_control(control);
            session.run(script).await
        }));
        Outcome {
            code: result.exit_code,
            stdout: String::from_utf8(result.stdout).unwrap(),
            stderr: String::from_utf8(result.stderr).unwrap(),
            cwd: result.cwd,
            sleeps: SLEEPS.with_borrow(Clone::clone),
        }
    }

    /// A `cancel` that comes `delay` after the script starts, and nothing after it.
    fn cancel_after(delay: Duration) -> impl futures::Stream<Item = ControlItem> {
        futures::stream::once(async move {
            tokio::time::sleep(delay).await;
            ControlItem::Cancel
        })
        .chain(futures::stream::pending())
    }

    const CANCEL: Duration = Duration::from_millis(50);
    const SECOND: Duration = Duration::from_secs(1);

    /// A cancel ends a script that waits, with INT: status 130, as a shell reports SIGINT, what
    /// the script wrote so far, nothing after it, and no note on stderr.
    #[test]
    fn a_cancel_ends_a_waiting_script() {
        let run = run_controlled(
            "echo start; sleep 100; echo after",
            cancel_after(CANCEL),
            None,
        );
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (130, "start\n", "")
        );
    }

    /// It reaches a loop of commands that never wait too, as the time limit does, and needs no
    /// KILL after it: no grace timer.
    #[test]
    fn a_cancel_ends_a_script_that_computes() {
        for script in [
            "echo start; while :; do x=1; done",
            "echo start; while [[ 1 ]]; do x=$((x+1)); done",
            "echo start; for ((;;)); do :; done",
        ] {
            let run = run_controlled(script, cancel_after(CANCEL), None);
            assert_eq!(run.code, 130, "{script}");
            assert_eq!(run.stdout, "start\n", "{script}");
            assert_eq!(run.stderr, "", "{script}");
            assert!(run.sleeps.is_empty(), "{script}: {:?}", run.sleeps);
        }
    }

    /// A script that ignores INT runs on: a cancel is a signal, not a kill. Only the time limit
    /// stops it.
    #[test]
    fn a_script_that_ignores_the_cancel_runs_to_its_time_limit() {
        let run = run_controlled(
            "trap '' INT; echo start; while :; do :; done",
            cancel_after(CANCEL),
            Some(LIMIT),
        );
        assert_eq!((run.code, run.stdout.as_str()), (124, "start\n"));
        assert_eq!(run.stderr, "bash: the call exceeded its 0.2 s time limit\n");
    }

    /// A script that catches INT runs its trap, as `bash -c` does when Ctrl+C reaches it: the INT
    /// also ends the `sleep` in front, the trap runs, and the script goes on to its own status.
    #[test]
    fn a_script_that_catches_the_cancel_runs_its_trap_and_goes_on() {
        let run = run_controlled(
            "trap 'echo cleanup' INT; echo start; sleep 100; echo after",
            cancel_after(CANCEL),
            None,
        );
        assert_eq!(
            (run.code, run.stdout.as_str()),
            (0, "start\ncleanup\nafter\n")
        );

        let run = run_controlled(
            "trap 'echo cleanup; exit 3' INT; echo start; sleep 100; echo after",
            cancel_after(CANCEL),
            None,
        );
        assert_eq!((run.code, run.stdout.as_str()), (3, "start\ncleanup\n"));
    }

    /// A caller that never cancels gets the script's own result.
    #[test]
    fn a_cancel_that_never_comes_changes_nothing() {
        let run = run_controlled("echo a; echo b", futures::stream::pending(), None);
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "a\nb\n", "")
        );
        assert!(run.sleeps.is_empty());
    }

    /// The run does not wait for a cancel once its script has ended.
    #[test]
    fn a_cancel_after_the_script_ended_changes_nothing() {
        let started = std::time::Instant::now();
        let run = run_controlled("echo done", cancel_after(2 * SECOND), None);
        assert!(started.elapsed() < SECOND, "{:?}", started.elapsed());
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (0, "done\n", "")
        );
    }

    /// A cancel that is already there when the script starts ends it before it runs anything,
    /// as a signal ends a process that has not had its first turn.
    #[test]
    fn a_cancel_before_the_script_starts_ends_it_at_once() {
        let run = run_controlled(
            "echo start; sleep 300",
            futures::stream::iter([ControlItem::Cancel]),
            None,
        );
        assert_eq!(
            (run.code, run.stdout.as_str(), run.stderr.as_str()),
            (130, "", "")
        );
        assert!(run.sleeps.is_empty());
    }

    /// A cancelled run still says where its script was, so the caller can continue there.
    #[test]
    fn a_cancelled_script_reports_its_directory() {
        let run = run_controlled("cd /tmp; sleep 300", cancel_after(CANCEL), None);
        assert_eq!((run.code, run.cwd.as_str()), (130, "/tmp"));
    }

    /// A time limit and a cancel due at the same moment end as the time limit does. The limit's
    /// timer is created before the control items are first polled, so it is due no later than a
    /// cancel with the same delay, and the limit is checked first.
    #[test]
    fn the_time_limit_wins_when_both_are_due() {
        let run = run_controlled("echo start; sleep 30", cancel_after(LIMIT), Some(LIMIT));
        assert_eq!((run.code, run.stdout.as_str()), (124, "start\n"));
        assert_eq!(run.stderr, "bash: the call exceeded its 0.2 s time limit\n");
    }

    /// A background job ignores INT, as in bash, so the cancel leaves it to the end of the run,
    /// which stops and reports it as after any other script.
    #[test]
    fn a_cancel_leaves_background_jobs_to_the_end_of_run() {
        let run = run_controlled(
            "sleep 300 & echo start; sleep 300",
            cancel_after(CANCEL),
            None,
        );
        assert_eq!((run.code, run.stdout.as_str()), (130, "start\n"));
        assert_eq!(
            run.stderr,
            "bash: stopped job [1] (pid 2, hangup): sleep 300\n"
        );
    }

    /// What a session wrote to stdout, and its status.
    struct Stdout(String);
    impl super::SessionOutput for Stdout {
        async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
            self.0.push_str(&String::from_utf8_lossy(&bytes));
            Ok(())
        }
        async fn stderr(&mut self, _: Vec<u8>) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs an interactive session on `input` with an empty prompt and the time limit if one is
    /// given, while `caller` runs; returns its status and what it wrote to stdout after the first
    /// prompt.
    fn interact(
        input: &[u8],
        caller: impl FnOnce(super::SessionInput) -> LocalBoxFuture<'static, ()>,
        limit: Option<Duration>,
    ) -> (u8, String) {
        SLEEPS.with_borrow_mut(Vec::clear);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let services = crate::ExecutionServices {
                sleep: counting_sleep,
                ..crate::ExecutionServices::default()
            };
            let mut session = Session::new_interactive_with_execution_services(services)
                .await
                .unwrap();
            if let Some(limit) = limit {
                session.set_time_limit(limit);
            }
            let session_input = super::SessionInput::default();
            session_input.push(b"PS1=\n");
            session_input.push(input);
            let caller = caller(session_input.clone());
            let mut output = Stdout(String::new());
            let identity = super::AgentIdentity::default();
            let (status, ()) = futures::join!(
                session.interact(session_input, &identity, &mut output),
                caller
            );
            let stdout = output
                .0
                .split_once("$ ")
                .map_or(output.0.clone(), |(_, rest)| rest.to_owned());
            (status, stdout)
        }))
    }

    /// A session's input that hangs up stops the command that runs with HUP, as a terminal's
    /// hang-up does: the shell runs its EXIT trap once and ends with 129, and no line it has not
    /// read runs.
    #[test]
    fn a_hang_up_stops_the_command_that_runs() {
        let (status, stdout) = interact(
            b"trap 'echo bye' EXIT\nsleep 300; echo never\necho never\n",
            hang_up_after(HANG_UP),
            None,
        );
        assert_eq!(status, 129);
        assert!(
            stdout.ends_with("bye\n") && !stdout.contains("never"),
            "{stdout}"
        );
        assert_eq!(stdout.matches("bye").count(), 1);
        assert_eq!(
            SLEEPS.with_borrow(Clone::clone)[0],
            Duration::from_secs(300)
        );
    }

    const HANG_UP: Duration = Duration::from_millis(50);

    /// A caller that hangs up the session's input `delay` after the session starts.
    fn hang_up_after(
        delay: Duration,
    ) -> impl FnOnce(super::SessionInput) -> LocalBoxFuture<'static, ()> {
        move |input| {
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                input.hang_up();
            })
        }
    }

    /// A shell that traps HUP outlives the hang-up, as bash does: the trap runs, the command line
    /// goes on, and the shell then ends at the end of its input with its EXIT trap, once.
    #[test]
    fn a_shell_that_traps_hup_outlives_the_hang_up() {
        let (status, stdout) = interact(
            b"trap 'echo hup' HUP; trap 'echo bye' EXIT\nsleep 300; echo x\necho never\n",
            hang_up_after(HANG_UP),
            None,
        );
        assert_eq!((status, stdout.as_str()), (129, "hup\nx\nbye\n"));
    }

    /// A hang-up while the EXIT trap runs ends the trap, and the trap does not run again.
    #[test]
    fn a_hang_up_during_the_exit_trap_does_not_run_it_again() {
        let (status, stdout) = interact(
            b"trap 'sleep 300; echo bye' EXIT\nexit\n",
            hang_up_after(HANG_UP),
            None,
        );
        assert_eq!((status, stdout.as_str()), (129, ""));
        let sleeps = SLEEPS.with_borrow(Clone::clone);
        let traps = sleeps
            .iter()
            .filter(|sleep| **sleep == Duration::from_secs(300));
        assert_eq!(traps.count(), 1, "{sleeps:?}");
    }

    /// A hang-up while the prompt expands stops the command that `PS1` or `PS2` runs, as it
    /// stops any other command: the shell runs its EXIT trap once and ends with 129 at once.
    #[test]
    fn a_hang_up_stops_the_prompt() {
        for input in [
            &b"trap 'echo bye' EXIT\nPS1='$(sleep 300)'\n"[..],
            &b"trap 'echo bye' EXIT\nPS2='$(sleep 300)'\necho 'open\n"[..],
        ] {
            let started = std::time::Instant::now();
            let (status, stdout) = interact(input, hang_up_after(HANG_UP), None);
            assert!(started.elapsed() < 30 * SECOND, "{:?}", started.elapsed());
            assert_eq!((status, stdout.as_str()), (129, "bye\n"));
        }
    }

    /// The time limit stops a session's shell with TERM, which the shell otherwise ignores for
    /// itself, so nothing on the line runs after the limit.
    #[test]
    fn the_time_limit_stops_the_session_shell() {
        let (status, stdout) = interact(
            b"sleep 100; echo after\n",
            |input| Box::pin(async move { input.end() }),
            Some(LIMIT),
        );
        assert_eq!((status, stdout.as_str()), (124, ""));
    }

    /// The session's shell ignores TERM and QUIT for itself, as an interactive bash does, but the
    /// commands it runs keep the default action.
    #[test]
    fn a_command_still_ends_on_a_signal_the_session_shell_ignores() {
        let (status, stdout) = interact(
            b"sh -c 'kill -TERM $$; echo no'; echo status $?\n\
              ( kill -QUIT $BASHPID; echo no ); echo sub $?\n\
              kill -TERM $$; echo shell $?\n",
            |input| {
                Box::pin(async move {
                    input.end();
                })
            },
            None,
        );
        assert_eq!(stdout, "status 143\nsub 131\nshell 0\n");
        assert_eq!(status, 0);
    }

    thread_local! {
        /// Whether a sleep the shell asked for has ended.
        static SLEPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn marking_sleep(duration: Duration) -> LocalBoxFuture<'static, ()> {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
            SLEPT.set(true);
        })
    }

    /// Each chunk the script wrote: its stream, its bytes and whether a sleep had ended by then.
    /// A reader that `refuses` its stdout fails every write to it.
    #[derive(Default)]
    struct Chunks {
        refuses: bool,
        chunks: Vec<(&'static str, Vec<u8>, bool)>,
    }

    impl super::SessionOutput for Chunks {
        async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
            if self.refuses {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.chunks.push(("stdout", bytes, SLEPT.get()));
            Ok(())
        }
        async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
            self.chunks.push(("stderr", bytes, SLEPT.get()));
            Ok(())
        }
    }

    fn run_live(script: &str, refuses: bool) -> (u8, Chunks) {
        SLEPT.set(false);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let services = crate::ExecutionServices {
                sleep: marking_sleep,
                ..crate::ExecutionServices::default()
            };
            let mut session = Session::new_with_execution_services(services)
                .await
                .unwrap();
            let mut chunks = Chunks {
                refuses,
                ..Chunks::default()
            };
            let code = session.run_with_output(script, &mut chunks).await;
            (code, chunks)
        }))
    }

    /// What the script writes reaches the reader before the script goes on to wait, each stream
    /// apart.
    #[test]
    fn output_reaches_the_reader_as_the_script_writes_it() {
        let (code, Chunks { chunks, .. }) = run_live(
            "echo out; echo err >&2; sleep 0.1; echo end; echo late >&2",
            false,
        );
        assert_eq!(code, 0);
        let chunks: Vec<_> = chunks
            .into_iter()
            .map(|(stream, bytes, slept)| (stream, String::from_utf8(bytes).unwrap(), slept))
            .collect();
        assert_eq!(
            chunks,
            [
                ("stdout", "out\n".to_owned(), false),
                ("stderr", "err\n".to_owned(), false),
                ("stdout", "end\n".to_owned(), true),
                ("stderr", "late\n".to_owned(), true),
            ]
        );
    }

    /// Output has no limit: all of it arrives, in pieces no larger than the stream holds.
    #[test]
    fn output_past_megabytes_arrives_whole() {
        let size = 3 << 20;
        let (code, Chunks { chunks, .. }) = run_live(&format!("yes y | head -c {size}"), false);
        assert_eq!(code, 0);
        let mut stdout = Vec::new();
        for (stream, bytes, _) in chunks {
            assert_eq!(stream, "stdout", "{}", String::from_utf8_lossy(&bytes));
            assert!(bytes.len() <= super::LIVE_CAPACITY, "{}", bytes.len());
            stdout.extend(bytes);
        }
        assert_eq!(stdout.len(), size);
        assert!(stdout.chunks(2).all(|pair| pair == b"y\n"));
    }

    /// A reader that has gone makes the writer's next write fail as a closed pipe does: SIGPIPE,
    /// status 141. The other stream still arrives.
    #[test]
    fn a_reader_that_has_gone_sends_sigpipe_to_the_writer() {
        let (code, Chunks { chunks, .. }) = run_live("yes; echo \"status=$?\" >&2", true);
        assert_eq!(code, 0);
        assert_eq!(chunks, [("stderr", b"status=141\n".to_vec(), false)]);
    }

    /// In a session, an `exec` redirection of one line stays for the next, and that line's
    /// output still reaches the reader as it is written.
    #[test]
    fn a_session_line_after_exec_writes_live_where_exec_pointed() {
        SLEPT.set(false);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (code, chunks) = runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let services = crate::ExecutionServices {
                sleep: marking_sleep,
                ..crate::ExecutionServices::default()
            };
            let mut session = Session::new_interactive_with_execution_services(services)
                .await
                .unwrap();
            let input = super::SessionInput::default();
            input.push(b"exec 2>&1\necho err >&2; sleep 0.1; echo late >&2\n");
            input.end();
            let mut chunks = Chunks::default();
            let code = session
                .interact(input, &super::AgentIdentity::default(), &mut chunks)
                .await;
            (code, chunks.chunks)
        }));
        assert_eq!(code, 0);
        let lines: Vec<_> = chunks
            .into_iter()
            .map(|(stream, bytes, slept)| (stream, String::from_utf8(bytes).unwrap(), slept))
            .filter(|(_, text, _)| text.ends_with('\n'))
            .collect();
        assert_eq!(
            lines,
            [
                ("stdout", "err\n".to_owned(), false),
                ("stdout", "late\n".to_owned(), true),
                // The end of the input writes `exit` through descriptor 2, which `exec` moved.
                ("stdout", "exit\n".to_owned(), true),
            ]
        );
    }

    /// A reader that keeps each stream, and refuses a write larger than a stream holds, as the
    /// host refuses one past the limit of its queue.
    #[derive(Default)]
    struct Bounded {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    impl super::SessionOutput for Bounded {
        async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
            keep(&mut self.stdout, bytes)
        }
        async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
            keep(&mut self.stderr, bytes)
        }
    }

    fn keep(stream: &mut Vec<u8>, bytes: Vec<u8>) -> std::io::Result<()> {
        if bytes.len() > super::LIVE_CAPACITY {
            return Err(std::io::Error::other(format!(
                "a write of {} bytes",
                bytes.len()
            )));
        }
        stream.extend(bytes);
        Ok(())
    }

    /// Runs an interactive session on `input` to the end of the input, writing to a [`Bounded`]
    /// reader. Returns the session's status, and its stdout after the first prompt and its stderr.
    fn interact_bounded(input: &[u8]) -> (u8, Vec<u8>, Vec<u8>) {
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
            let session_input = super::SessionInput::default();
            session_input.push(input);
            session_input.end();
            let mut output = Bounded::default();
            let status = session
                .interact(session_input, &super::AgentIdentity::default(), &mut output)
                .await;
            let first_prompt = output.stdout.windows(2).position(|pair| pair == b"$ ");
            let stdout = output.stdout.split_off(first_prompt.map_or(0, |at| at + 2));
            (status, stdout, output.stderr)
        }))
    }

    /// A prompt whose expansion writes more than a stream holds still ends, as what it writes
    /// reaches the reader while the prompt expands.
    #[test]
    fn a_prompt_that_writes_past_the_capacity_ends() {
        let (status, _, stderr) = interact_bounded(b"PS1='$(yes | head -c 65537 >&2)'\nexit\n");
        assert_eq!(status, 0);
        let mut expected = b"y\n".repeat(32768);
        expected.extend(b"yexit\n");
        assert_eq!(stderr.len(), expected.len());
        assert!(
            stderr == expected,
            "{:?}",
            String::from_utf8_lossy(&stderr[65530..])
        );
    }

    /// What a synchronous builtin writes past the capacity at once, and a prompt longer than the
    /// capacity, reach a reader that refuses larger writes whole.
    #[test]
    fn output_past_the_capacity_reaches_a_reader_with_a_write_limit_whole() {
        let (status, stdout, stderr) = interact_bounded(
            b"PS1=\nx=A; for ((i=0;i<20;i++)); do x=$x$x; done\ndeclare -p x\nPS1=$x\nexit\n",
        );
        assert_eq!(
            (status, String::from_utf8_lossy(&stderr).as_ref()),
            (0, "exit\n")
        );
        let x = "A".repeat(1 << 20);
        let expected = format!("declare -- x=\"{x}\"\n{x}");
        assert_eq!(stdout.len(), expected.len());
        assert!(stdout == expected.as_bytes());
    }
}
