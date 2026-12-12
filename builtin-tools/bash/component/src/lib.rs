//! Shell execution in an existing agent's filesystem and tool context.
//!
//! A `run` call owns a fresh shell, like a new `bash -c`. The caller chooses only the working
//! directory it starts in; variables, functions, aliases, options, traps, jobs and process
//! numbers end with the call. A `session` call owns one interactive shell, like `bash -i`, that
//! reads its commands from the call's input and keeps that state from one command to the next
//! until it exits. Permissions, active tasks and human workflows never cross calls.

use bash_shell::session::{AgentIdentity, Session, SessionInput, SessionOutput, check_working_dir};
use golem_rust::agentic::{InputStream, OutputStream};
use golem_rust::tool::ProcessExitStatus;
use golem_rust::{
    FromSchema, FromWire, IntoSchema, IntoWire, ToolError, WireSchema, tool_definition,
    tool_implementation,
};

#[cfg(any(target_arch = "wasm32", test))]
mod adapter;
#[cfg(target_arch = "wasm32")]
mod execution;

/// Smallest `$$` given to a new session; lower numbers look like system processes.
const MIN_SHELL_PID: i32 = 1_000;
/// Linux's default `pid_max` ceiling.
const MAX_PID: i32 = 4_194_303;
/// How many seconds a call runs before it is stopped, unless the caller says otherwise.
pub const DEFAULT_TIMEOUT: u32 = 600;
/// The longest time limit a caller may ask for, in seconds.
pub const MAX_TIMEOUT: u32 = 3_600;

/// Maps a random draw uniformly onto the documented `$$` range.
pub fn new_shell_pid(random: u64) -> i32 {
    let span = u64::try_from(MAX_PID - MIN_SHELL_PID + 1).unwrap_or(1);
    MIN_SHELL_PID + i32::try_from(random % span).unwrap_or(0)
}

#[cfg(target_arch = "wasm32")]
fn random_u64() -> u64 {
    // Golem records guest randomness, so replay draws the same number.
    golem_rust::wasip3::random::random::get_random_u64()
}

#[cfg(not(target_arch = "wasm32"))]
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

#[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
pub struct BashResult {
    pub exit_code: u8,
    /// Where the script ended; pass it as `cwd` to continue there.
    pub cwd: String,
}

#[derive(Debug, Clone, ToolError)]
pub enum BashError {
    #[tool_error(kind = "usage-error", exit_code = 2)]
    InvalidCwd { reason: String },
    #[tool_error(kind = "usage-error", exit_code = 2)]
    InvalidTimeout { reason: String },
    #[tool_error(kind = "runtime-error", exit_code = 1)]
    Internal { reason: String },
}

/// Run Bash scripts in the agent's filesystem and tool context.
///
/// Use shell commands, pipelines and redirections to inspect or modify files and call bound
/// tools. Each `run` call starts a fresh shell; shell variables, functions and jobs do not persist
/// between calls. Filesystem changes do persist. `session` is an interactive shell for a person.
#[tool_definition(version = "0.4.0")]
pub trait Bash {
    /// Execute a Bash script, stream its stdout and stderr, and return its exit code and the final
    /// working directory.
    ///
    /// Each call starts a fresh shell in the agent's filesystem and tool context. Pass an absolute
    /// `cwd`, or leave it empty to use the default directory. Pass a previous result's `cwd` to
    /// continue in that directory; shell variables, functions and jobs do not persist between calls.
    /// `timeout` defaults to 600 seconds and must be between 1 and 3600 seconds.
    /// A script still running after `timeout` seconds is stopped with TERM, then
    /// KILL a second later, and the call returns exit code 124. `stdin` is not the script's
    /// input: a caller that fails it stops the script with INT, then KILL a second later, and
    /// the call returns exit code 130. Clean EOF does not stop the script.
    ///
    /// The script's output reaches `stdout` and `stderr` as the script writes it, byte for byte.
    /// A caller that stops reading a stream makes the script's later writes to it fail, as writes
    /// to a closed pipe do.
    #[arg(cwd = "option", default = "")]
    #[arg(script = "positional")]
    #[arg(timeout = "option", default = 600)]
    #[arg(stderr, channel = "stderr")]
    async fn run(
        &self,
        cwd: String,
        script: String,
        timeout: u32,
        stdin: Option<InputStream>,
        stdout: OutputStream,
        stderr: OutputStream,
    ) -> Result<BashResult, BashError>;

    /// Run an interactive shell that reads its commands from `stdin`, as `bash -i` does.
    ///
    /// The shell keeps its directory, variables, functions, aliases, options and history from one
    /// command to the next. Before it reads a command it writes its prompt to stdout: `PS1`, or by
    /// default the agent's key and the directory, such as `Report("q3"):/data$ `. A command reads
    /// the input that follows it on `stdin`. Each command's output is written as the command writes
    /// it. The shell exits on `exit` or at the end of `stdin`, and the call returns its exit
    /// status. History stays in memory. Commands see no terminal.
    #[arg(stderr, channel = "stderr")]
    async fn session(
        &self,
        stdin: InputStream,
        stdout: OutputStream,
        stderr: OutputStream,
    ) -> Result<ProcessExitStatus, BashError>;
}

struct BashImpl;

#[tool_implementation]
impl Bash for BashImpl {
    async fn run(
        &self,
        cwd: String,
        script: String,
        timeout: u32,
        stdin: Option<InputStream>,
        stdout: OutputStream,
        stderr: OutputStream,
    ) -> Result<BashResult, BashError> {
        let mut output = CallOutput { stdout, stderr };
        run_script(&cwd, &script, timeout, stdin, &mut output).await
    }

    async fn session(
        &self,
        stdin: InputStream,
        stdout: OutputStream,
        stderr: OutputStream,
    ) -> Result<ProcessExitStatus, BashError> {
        run_session(stdin, stdout, stderr).await
    }
}

/// Where a call's output goes: its output streams. A stream the caller stopped reading fails
/// the write, as a closed pipe does.
struct CallOutput {
    stdout: OutputStream,
    stderr: OutputStream,
}

impl SessionOutput for CallOutput {
    async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.stdout.write(bytes).await.map_err(closed)
    }

    async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.stderr.write(bytes).await.map_err(closed)
    }
}

fn closed(
    error: golem_rust::golem_agentic::golem::tool::streams::StreamWriteError,
) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, format!("{error:?}"))
}

/// Copies the call's `stdin` into the session's input, waiting while the input is full, so the
/// host holds what the shell has not read yet. Its clean end ends the input; a failure hangs it
/// up, as a terminal that goes away. The stream gives a failure only after the items in front of
/// it. While the shell has no room for a chunk, the next item is read and held, so a failure
/// right behind that chunk hangs up the input without waiting for room. Any further item waits
/// in the stream until the shell reads: a failure behind it stays unseen while the command that
/// runs does not read `stdin`.
#[cfg(any(target_arch = "wasm32", test))]
async fn pump<E: std::fmt::Debug>(
    stdin: impl futures::Stream<Item = Result<Vec<u8>, E>>,
    input: SessionInput,
) {
    use futures::StreamExt as _;
    use futures::future::Either;
    let mut stdin = std::pin::pin!(stdin);
    let mut held = None;
    loop {
        let chunk = match held.take() {
            Some(item) => item,
            None => stdin.next().await,
        };
        let chunk = match chunk {
            Some(Ok(chunk)) => chunk,
            Some(Err(failure)) => {
                log::warn!("session stdin failed: {failure:?}");
                return input.hang_up();
            }
            None => return input.end(),
        };
        let send = std::pin::pin!(input.send(&chunk));
        if let Either::Right((item, send)) = futures::future::select(send, stdin.next()).await {
            if let Some(Err(failure)) = &item {
                log::warn!("session stdin failed: {failure:?}");
                return input.hang_up();
            }
            held = Some(item);
            send.await;
        }
    }
}

pub async fn run_session(
    stdin: InputStream,
    stdout: OutputStream,
    stderr: OutputStream,
) -> Result<ProcessExitStatus, BashError> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = wasi_logger::Logger::install();
        log::set_max_level(log::LevelFilter::Info);
    }
    #[cfg(target_arch = "wasm32")]
    let session = Session::new_interactive_with_execution_services(execution::services()).await;
    #[cfg(not(target_arch = "wasm32"))]
    let session = Session::new_interactive().await;
    let mut session = session.map_err(|error| {
        log::error!("cannot start shell: {error}");
        BashError::Internal {
            reason: format!("cannot start shell: {error}"),
        }
    })?;
    #[cfg(target_arch = "wasm32")]
    let shadowed = adapter::install(&mut session)
        .await
        .map_err(|reason| BashError::Internal { reason })?;
    #[cfg(not(target_arch = "wasm32"))]
    let shadowed: Vec<String> = vec![];
    let shell_pid = new_shell_pid(random_u64());
    session.seed_process_ids(shell_pid, shell_pid + 1);
    let mut output = CallOutput { stdout, stderr };
    warn_of_shadowed_tools(shadowed, &mut output).await;
    let identity = AgentIdentity::from_env(|name| std::env::var(name).ok());
    let input = SessionInput::default();
    // The shell ends the call; the end of the input only ends what the shell reads.
    #[cfg(target_arch = "wasm32")]
    let feed = async {
        // The stream keeps a read that `pump` stops waiting for, so no item is lost.
        let stdin = futures::stream::unfold(stdin, |mut stdin| async move {
            stdin.next().await.map(|item| (item, stdin))
        });
        pump(stdin, input.clone()).await;
        std::future::pending::<u8>().await
    };
    // Natively there is no input to read: the session ends at once.
    #[cfg(not(target_arch = "wasm32"))]
    let feed = {
        drop(stdin);
        input.end();
        std::future::pending::<u8>()
    };
    let shell = session.interact(input.clone(), &identity, &mut output);
    let (exit_code, _) = futures::future::select(std::pin::pin!(shell), std::pin::pin!(feed))
        .await
        .factor_first();
    Ok(ProcessExitStatus { exit_code })
}

/// Completes when the caller fails or cancels `stdin`. Data is not the script's input and is
/// dropped; clean EOF and other terminal kinds ask for nothing, so this then never completes.
#[cfg(target_arch = "wasm32")]
async fn stop_requested(mut stdin: InputStream) {
    use golem_rust::golem_agentic::golem::tool::streams::ByteStreamFailure;
    loop {
        match stdin.next().await {
            Some(Ok(_)) => {}
            Some(Err(ByteStreamFailure::Failed(_) | ByteStreamFailure::Cancelled)) => return,
            Some(Err(_)) | None => std::future::pending::<()>().await,
        }
    }
}

pub async fn run_script(
    cwd: &str,
    script: &str,
    timeout: u32,
    stdin: Option<InputStream>,
    output: &mut impl SessionOutput,
) -> Result<BashResult, BashError> {
    #[cfg(target_arch = "wasm32")]
    {
        // golem-rust installs its logger only in an agent's constructor; a tool component has
        // none. A second install fails harmlessly: the first logger stands.
        let _ = wasi_logger::Logger::install();
        log::set_max_level(log::LevelFilter::Info);
    }
    // Check the directory before anything runs; a bad one must never fall back to executing
    // the script somewhere else.
    if !cwd.is_empty() {
        check_working_dir(cwd).map_err(rejected_cwd)?;
    }
    if !(1..=MAX_TIMEOUT).contains(&timeout) {
        let reason = format!("timeout {timeout}: must be between 1 and {MAX_TIMEOUT} seconds");
        log::warn!("timeout rejected: {reason}");
        return Err(BashError::InvalidTimeout { reason });
    }
    #[cfg(target_arch = "wasm32")]
    let session = Session::new_with_execution_services(execution::services()).await;
    #[cfg(not(target_arch = "wasm32"))]
    let session = Session::new().await;
    let mut session = session.map_err(|error| {
        log::error!("cannot start shell: {error}");
        BashError::Internal {
            reason: format!("cannot start shell: {error}"),
        }
    })?;
    #[cfg(target_arch = "wasm32")]
    let shadowed = adapter::install(&mut session)
        .await
        .map_err(|reason| BashError::Internal { reason })?;
    #[cfg(not(target_arch = "wasm32"))]
    let shadowed: Vec<String> = vec![];
    // Each call is a new process with its own `$$`, so two calls writing `/tmp/out.$$` at the
    // same time do not collide.
    let shell_pid = new_shell_pid(random_u64());
    session.seed_process_ids(shell_pid, shell_pid + 1);
    if !cwd.is_empty() {
        session.set_working_dir(cwd).map_err(rejected_cwd)?;
    }
    session.set_time_limit(std::time::Duration::from_secs(u64::from(timeout)));
    #[cfg(target_arch = "wasm32")]
    if let Some(stdin) = stdin {
        session.set_stop_request(stop_requested(stdin));
    }
    // Natively nothing stops a script, as nothing limits its time.
    #[cfg(not(target_arch = "wasm32"))]
    drop(stdin);

    warn_of_shadowed_tools(shadowed, output).await;
    let exit_code = session.run_with_output(script, output).await;
    Ok(BashResult {
        exit_code,
        cwd: session.cwd().display().to_string(),
    })
}

/// Says on stderr which bound tools a local command of the same name hides.
async fn warn_of_shadowed_tools(shadowed: Vec<String>, output: &mut impl SessionOutput) {
    for name in shadowed {
        log::warn!("bound tool {name:?} is shadowed by a local command");
        let note = format!("bash: bound tool {name:?} is shadowed by a local command\n");
        if let Err(error) = output.stderr(note.into_bytes()).await {
            log::warn!("stderr: {error}");
        }
    }
}

fn rejected_cwd(reason: String) -> BashError {
    log::warn!("cwd rejected: {reason}");
    BashError::InvalidCwd { reason }
}

#[cfg(test)]
mod tests;
