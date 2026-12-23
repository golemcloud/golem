// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `golem ssh`: a local command prompt over an agent's bound bash tool.
//!
//! Every submitted line is one `run` call, the same call `function invoke --actor` makes. It is a
//! scalar call, or one through the live session when the tool's `run` can be stopped: Ctrl+C
//! then stops the command, where otherwise it only stops the wait. The session remembers only
//! the directory each call ended in and passes it as `--cwd` to the next; no other shell state
//! crosses calls. Reading the next line happens locally and holds no invocation open on the
//! agent.

mod backdrop;
mod completion;
mod contract;
mod editor;
mod git;
mod highlight;
mod history;
mod live;
mod look;
mod progress;
mod syntax;

use self::completion::{Completions, Fetch};
pub(crate) use self::contract::NOT_RUN_EXIT;
use self::contract::{
    BashResult, CallFailure, CancelOutcome, Dimming, Gathered, INTERRUPTED_EXIT, InputMode,
    LocalCommand, Outcome, PromptPart, banner, check_run_contract, classify_cancel,
    classify_live_error, decode_live_result, decode_result, decorated, ended, exit_code,
    failed_agent_notice, global_args, help_text, input_mode, interrupted_message, local_command,
    lookup_command, prompt, run_argv, run_can_be_stopped, runs_nothing, sandboxed_agent_notice,
    strip_cursor_reports, time_limit, tools_listing,
};
use self::editor::{PLAIN_CONTINUATION, SshPrompt};
use self::history::{SessionHistory, history_file};
use self::live::CallKey;
use self::look::{Loader, Palette, Readiness, shown, shown_message};
use self::progress::{Drawing, Ticker};
use crate::agent_help_hints::is_agent_help_enabled;
use crate::command_handler::Handlers;
use crate::command_handler::interactive::stdin_is_terminal;
use crate::command_handler::invocation;
use crate::command_handler::tool::ToolOwner;
use crate::context::Context;
use crate::error::service::{MapServiceError, ServiceError, ServiceErrorKind};
use crate::error::{ContextInitHintError, HintError, NonSuccessfulExit, PipedExitCode};
use crate::log::{
    LogOutput, Output, discard_held_log, end_for_closed_output, is_closed_pipe, log_anyhow_error,
    log_error, log_preformatted, log_warn, logln, set_log_output,
};
use crate::model::agent::RawAgentId;
use anyhow::anyhow;
use golem_client::api::{InvocationClient, WorkerClient};
use golem_common::base_model::tool::ToolName;
use golem_common::model::AgentStatus;
use golem_common::schema::ExternalTypedSchemaValue;
use golem_common::schema::tool::Tool;
use golem_schema::tool::argv::{self, ParsedToolArguments};
use reedline::{Color, Reedline, Signal};
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};
use tracing::debug;
use uuid::Uuid;

pub struct SshCommandHandler {
    ctx: Arc<Context>,
}

/// A connected session: the owner, the validated tool and the one piece of remembered state.
struct Session {
    owner: ToolOwner,
    /// The agent as the user named it.
    agent: String,
    tool: String,
    definition: Tool,
    timeout: Option<u32>,
    /// The directory the session started in; empty means the agent's starting directory.
    start_cwd: String,
    /// The directory the last command ended in, passed as `--cwd` to the next one.
    cwd: String,
    /// Whether `run` takes `--timeout`, which then bounds the editor's helper scripts.
    helper_timeout: bool,
    /// Whether Ctrl+C stops a running command: `run` then goes through the live session.
    stoppable: bool,
    /// Which agent answered first. One deleted and made again under the same name answers
    /// with another fingerprint.
    fingerprint: Option<Uuid>,
    /// Set while the agent is known to be busy, when a helper script would only wait behind
    /// what it is doing and be given up on.
    busy: Arc<AtomicBool>,
}

/// How an interactive session reads and draws, read off the terminal before it connects.
struct Terminal {
    mode: InputMode,
    /// Colours at all, which give the session its block look.
    colorize: bool,
    palette: Palette,
    loader: Loader,
    /// The palette for what is written on stderr, when stderr is a terminal too.
    styled: Option<Palette>,
    /// The band behind every prompt, when the prompts have one.
    band: Option<&'static str>,
}

enum Submission {
    Completed(BashResult),
    /// Ctrl+C stopped the script; this is what it had produced.
    Stopped(BashResult),
    Failed(CallFailure),
    /// Ctrl+C stopped waiting; this is what the cancel request then did.
    Interrupted(CancelOutcome),
}

/// Where a command that runs through the live session gets the fingerprint of its agent. The
/// live result does not carry it; the agent's metadata does.
#[derive(Clone, Copy)]
enum LiveFingerprint {
    /// What the caller has: the prompt read it before the command, or nothing compares it.
    Known(Option<Uuid>),
    /// Read from the agent's metadata while the command runs.
    Unread,
}

/// How long the editor waits for a helper script before it gives up on it.
const HELPER_WAIT: Duration = Duration::from_secs(3);

/// How long Ctrl+C waits for one answer: the result of a stopped command, the lookup of that
/// result, or the answer to a cancel request.
const CANCEL_WAIT: Duration = Duration::from_secs(5);

/// How long a prompt waits to learn what the agent is doing before it is drawn without that.
const STATUS_WAIT: Duration = Duration::from_secs(1);

/// How long the request that takes a timed-out helper script out of the agent's queue may
/// take before the editor moves on without its answer.
const HELPER_CANCEL_WAIT: Duration = Duration::from_secs(1);

/// The tool's own limit on a helper script, in seconds.
const HELPER_TIME_LIMIT: u32 = 5;

/// How long `tools` waits for the list before it says there was no answer.
const TOOLS_WAIT: Duration = Duration::from_secs(15);

/// Runs the editor's helper scripts on the agent. The editor calls it from its blocking
/// thread, never from an async task.
struct AgentFetcher {
    ctx: Arc<Context>,
    owner: ToolOwner,
    tool: String,
    definition: Tool,
    with_timeout: bool,
    runtime: tokio::runtime::Handle,
    /// Shared with the session: the agent is busy, so a script would only wait.
    busy: Arc<AtomicBool>,
}

impl Fetch for AgentFetcher {
    fn run(&self, cwd: &str, script: &str) -> Option<String> {
        if self.busy.load(Ordering::Relaxed) {
            return None;
        }
        let argv = run_argv(cwd, self.with_timeout.then_some(HELPER_TIME_LIMIT), script);
        let Ok(ParsedToolArguments::Invoke {
            command_path,
            input,
        }) = argv::parse(&self.definition, &argv)
        else {
            return None;
        };
        let input = ExternalTypedSchemaValue::try_from(*input).ok()?;
        let key = CallKey::fresh();
        // A helper's output is for the editor, never for the screen.
        let mut stdout = Vec::new();
        let mut stderr = tokio::io::sink();
        let call = live::run_live(
            &self.ctx,
            &self.owner,
            &self.tool,
            command_path,
            input,
            &key,
            false,
            &mut stdout,
            &mut stderr,
            std::future::pending(),
            std::future::pending(),
        );
        let give_up = async {
            debug!("a helper script got no answer in time");
            // The next ones would wait as long, each holding the prompt, so none is sent until
            // a command has come back.
            self.busy.store(true, Ordering::Relaxed);
            // The agent is busy and the script is still queued: take it out again, without
            // holding the prompt for long if that request is slow as well.
            let cancel = cancel_call(&self.ctx, &self.owner, &key);
            let _ = tokio::time::timeout(HELPER_CANCEL_WAIT, cancel).await;
        };
        let response = self
            .runtime
            .block_on(within(HELPER_WAIT, call, give_up))?
            .inspect_err(|error| debug!(error = %error, "a helper script failed"))
            .ok()?;
        let result = decode_live_result(response).ok()?;
        (result.exit_code == 0).then(|| String::from_utf8_lossy(&stdout).into_owned())
    }
}

/// Awaits `call` for at most `wait`. When it has not answered by then, runs `give_up` and
/// answers `None`.
async fn within<T>(
    wait: Duration,
    call: impl Future<Output = T>,
    give_up: impl Future<Output = ()>,
) -> Option<T> {
    match tokio::time::timeout(wait, call).await {
        Ok(answer) => Some(answer),
        Err(_) => {
            give_up.await;
            None
        }
    }
}

/// Asks Golem to cancel the call under its accepted key, and reads what the call's state is
/// after the request. A call that has started only records the request and runs on.
async fn cancel_call(
    ctx: &Arc<Context>,
    owner: &ToolOwner,
    key: &CallKey,
) -> anyhow::Result<CancelOutcome> {
    let agent = owner
        .agent_id
        .as_ref()
        .ok_or_else(|| anyhow!("the session has no agent"))?;
    let accepted = key
        .accepted()
        .ok_or_else(|| anyhow!("the server had not accepted the command"))?;
    let answer = ctx
        .golem_clients()
        .await?
        .invocation
        .cancel_invocation(
            &owner.environment.environment_id.0,
            &format!("{agent}.{accepted}"),
        )
        .await;
    let summary = invocation::cancel_answer(answer).map_service_error()?;
    Ok(match summary.state {
        golem_client::model::InvocationState::Cancelled => CancelOutcome::Cancelled,
        state if invocation::is_terminal(&state) => CancelOutcome::Finished,
        _ => CancelOutcome::Running { error: None },
    })
}

impl SshCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn cmd_ssh(
        &self,
        agent: RawAgentId,
        command: Option<String>,
        tool: ToolName,
        cwd: Option<String>,
        timeout: Option<u32>,
    ) -> anyhow::Result<()> {
        // Only the script's output may reach stdout. Without a terminal to talk to (with `-c` or
        // piped input), the CLI's own messages are held back until something fails.
        let _log_output = LogOutput::new(if command.is_some() || !stdin_is_terminal() {
            Output::BufferedUntilErr
        } else {
            Output::Stderr
        });
        self.ctx.silence_app_context_init().await;

        let connected = tokio::select! {
            connected = self.connect(&agent, tool.as_str(), timeout) => connected,
            // From here on Ctrl+C is the session's to answer. While it connects, it ends it.
            _ = tokio::signal::ctrl_c() => return Err(anyhow!(PipedExitCode(INTERRUPTED_EXIT))),
        };
        let mut session = match connected {
            Ok((owner, definition)) => Session {
                helper_timeout: check_run_contract(&definition, true).is_ok(),
                stoppable: run_can_be_stopped(&definition),
                owner,
                agent: agent.0,
                tool: tool.as_str().to_string(),
                definition,
                timeout,
                start_cwd: cwd.clone().unwrap_or_default(),
                cwd: cwd.unwrap_or_default(),
                fingerprint: None,
                busy: Arc::default(),
            },
            Err(error) => return Err(self.connect_failure(error)),
        };
        // A sandbox runs no commands, so the session ends before anything is submitted.
        if self.agent_state(&session).await.0 == Readiness::Sandboxed {
            set_log_output(Output::Stderr);
            log_error(sandboxed_agent_notice(&session.agent));
            return Err(anyhow!(PipedExitCode(NOT_RUN_EXIT)));
        }

        let status = match command {
            Some(script) => self.run_once(&session, &script).await,
            None => self.run_interactive(&mut session, self.terminal()).await,
        };
        // What the CLI held back is shown only for a failure of its own, which has shown it.
        discard_held_log();
        match status {
            0 => Ok(()),
            status => Err(anyhow!(PipedExitCode(status))),
        }
    }

    /// Resolves the existing agent, describes the named binding once, and checks its contract
    /// before anything is submitted.
    async fn connect(
        &self,
        agent: &RawAgentId,
        tool: &str,
        timeout: Option<u32>,
    ) -> anyhow::Result<(ToolOwner, Tool)> {
        let tool_handler = self.ctx.tool_handler();
        let owner = tool_handler.resolve_tool_owner(agent.clone()).await?;
        let definition = tool_handler
            .describe_bound_tool(&owner, tool)
            .await
            .map_err(|error| describe_failure(error, &agent.0, tool))?
            .definition;
        check_run_contract(&definition, timeout.is_some()).map_err(|reason| {
            anyhow!(
                "`{tool}` on {} is not a compatible bash tool: {reason}",
                agent.0
            )
        })?;
        Ok((owner, definition))
    }

    /// Reports a failed connection and exits 255, as nothing ran. Errors the CLI reports with its
    /// own hints keep their usual handling.
    fn connect_failure(&self, error: anyhow::Error) -> anyhow::Error {
        set_log_output(Output::Stderr);
        if error.is::<HintError>() || error.is::<ContextInitHintError>() {
            return error;
        }
        if !error.is::<NonSuccessfulExit>() {
            log_anyhow_error(&error);
        }
        anyhow!(PipedExitCode(NOT_RUN_EXIT))
    }

    /// Reads off the terminal how a session at it reads and draws.
    fn terminal(&self) -> Terminal {
        // An AI coding agent, as the CLI's help recognises one, gets a plain session.
        let agent = is_agent_help_enabled();
        let mode = input_mode(stdin_is_terminal(), std::io::stdout().is_terminal(), agent);
        let colorize = decorated(mode, self.ctx.should_colorize(), agent);
        let palette = Palette::detect(|name| std::env::var(name).ok());
        let styled = (colorize && std::io::stderr().is_terminal()).then_some(palette);
        let banded = styled.is_some() && mode == InputMode::Editor && palette == Palette::Rich;
        Terminal {
            mode,
            colorize,
            palette,
            loader: Loader::detect(|name| std::env::var(name).ok()),
            styled,
            band: banded
                .then(|| backdrop::band(|name| std::env::var(name).ok()))
                .flatten(),
        }
    }

    fn fetcher(&self, session: &Session) -> AgentFetcher {
        AgentFetcher {
            ctx: self.ctx.clone(),
            owner: session.owner.clone(),
            tool: session.tool.clone(),
            definition: session.definition.clone(),
            with_timeout: session.helper_timeout,
            runtime: tokio::runtime::Handle::current(),
            busy: session.busy.clone(),
        }
    }

    /// The agent's history file, or history for this session only when the file cannot be used.
    fn history(&self, session: &Session) -> SessionHistory {
        let Some(agent) = &session.owner.agent_id else {
            return SessionHistory::in_memory();
        };
        let path = history_file(
            self.ctx.config_dir(),
            self.ctx.worker_service_url().as_str(),
            &session.owner.application_name.to_string(),
            &session.owner.environment_name.to_string(),
            &agent.to_string(),
        );
        SessionHistory::open(&path).unwrap_or_else(|error| {
            log_warn(format!(
                "the command history in {} cannot be used ({error}); this session's commands \
                 will not be kept",
                path.display()
            ));
            SessionHistory::in_memory()
        })
    }

    /// `-c`: one submission. On success the process output is exactly the script's.
    async fn run_once(&self, session: &Session, script: &str) -> u8 {
        let key = CallKey::fresh();
        // One command: no earlier agent is there to compare its agent with.
        let fingerprint = LiveFingerprint::Known(None);
        let shown = Shown::new(None, false);
        let submission = self
            .submit(session, script, &key, fingerprint, &shown)
            .await
            .0;
        let unanswered = shown.unanswered_interrupts();
        let lost = match shown.end(ctrl_c(unanswered >= 1)).await {
            Drained::Shown { lost, .. } => lost,
            Drained::Dropped(_) => exit_for_dropped_output(),
        };
        match submission {
            // A stopped script exits with the status the stop gave it.
            Submission::Completed(result) | Submission::Stopped(result) => match lost {
                None => exit_code(Outcome::Ran(result.exit_code)),
                Some(error) => output_lost(result.exit_code, &error),
            },
            Submission::Failed(failure) => {
                self.report_failure(session, &failure, &key);
                if matches!(failure, CallFailure::Unknown(_)) {
                    self.report_unknown(session, &key).await;
                }
                exit_code(Outcome::NotRun)
            }
            Submission::Interrupted(outcome) => {
                self.report_interrupted(session, &key, &outcome, None);
                exit_code(Outcome::Interrupted)
            }
        }
    }

    async fn run_interactive(&self, session: &mut Session, terminal: Terminal) -> u8 {
        let Terminal {
            mode,
            colorize,
            palette,
            loader,
            styled,
            band,
        } = terminal;
        let at_terminal = mode != InputMode::Lines;
        // Output of a command that could not be written.
        let mut lost_output = false;
        if let Some(palette) = styled {
            log_preformatted(look::banner(&session.agent, &session.tool, palette));
        } else if at_terminal {
            logln(banner(&session.agent, &session.tool));
        }
        let completions = Completions::new(Arc::new(self.fetcher(session)), &session.cwd);
        let mut input = match mode {
            InputMode::Editor => {
                // Fetched once and in the background, so command names are coloured from the
                // first prompt on.
                let loader = completions.clone();
                tokio::task::spawn_blocking(move || {
                    loader.load_commands();
                });
                if colorize {
                    // The list of completions marks the agent's tools among the command names.
                    let tool_handler = self.ctx.tool_handler();
                    let owner = session.owner.clone();
                    let known = completions.clone();
                    tokio::spawn(async move {
                        if let Ok(names) = tool_handler.registered_tool_names(&owner).await {
                            known.set_tools(names);
                        }
                    });
                }
                let editor = editor::build(
                    colorize.then_some(palette),
                    self.history(session),
                    completions.clone(),
                );
                Input::Editor(Some(Box::new(editor)))
            }
            InputMode::PromptedLines | InputMode::Lines => {
                match Input::lines(mode == InputMode::PromptedLines) {
                    Ok(input) => input,
                    Err(error) => {
                        set_log_output(Output::Stderr);
                        log_error(format!("the commands could not be read: {error:#}"));
                        return exit_code(Outcome::NotRun);
                    }
                }
            }
        };
        let mut history_failed = false;
        // The indicator belongs to the editor. It is drawn as wide as the window is at the time.
        let show_progress = mode == InputMode::Editor && std::io::stderr().is_terminal();

        let mut last_status = 0;
        let mut last_elapsed = None;
        let mut branch: Option<String> = None;
        // The branch may be another one than the one read: none was read yet, or a command ran
        // that could have changed it.
        let mut branch_stale = true;
        loop {
            let line = prompt(&session.agent, &session.cwd, last_status, |part, text| {
                paint(colorize, part, text)
            });
            // The prompt that reads the agent's metadata has its fingerprint for the command.
            let mut live_fingerprint = LiveFingerprint::Unread;
            let editor = if colorize && input.is_editor() {
                let (readiness, queue, fingerprint) = self.agent_state(session).await;
                live_fingerprint = LiveFingerprint::Known(fingerprint);
                if readiness == Readiness::Ready {
                    session.busy.store(false, Ordering::Relaxed);
                }
                if branch_stale {
                    // A branch that may be the wrong one is not shown.
                    branch = None;
                    // It is read with a command on the agent, so only when the agent has git
                    // and would run the command at once.
                    if readiness == Readiness::Ready
                        && !session.cwd.is_empty()
                        && completions
                            .commands()
                            .is_some_and(|commands| commands.contains("git"))
                    {
                        let fetcher = self.fetcher(session);
                        let cwd = session.cwd.clone();
                        branch = tokio::task::spawn_blocking(move || git::branch(&fetcher, &cwd))
                            .await
                            .unwrap_or(None);
                        branch_stale = false;
                    }
                }
                let columns =
                    crossterm::terminal::size().map_or(80, |(columns, _)| usize::from(columns));
                let (room, with_result) = look::layout(
                    columns,
                    look::result_width(last_status, last_elapsed, queue),
                );
                SshPrompt {
                    left: format!(
                        "{}\n{}",
                        look::context(
                            readiness,
                            &session.agent,
                            &session.cwd,
                            branch.as_deref(),
                            palette,
                            band,
                            room,
                        ),
                        look::marker(last_status == 0)
                    ),
                    right: if with_result {
                        look::result(last_status, last_elapsed, queue, palette, band)
                    } else {
                        String::new()
                    },
                    continuation: look::CONTINUATION,
                }
            } else {
                SshPrompt::plain(line.clone())
            };
            let prompt = PromptText {
                editor,
                line,
                spaced: colorize,
            };
            let line = match input.read(prompt).await {
                Ok(ReadLine::Line(line)) => line,
                Ok(ReadLine::Cancelled) => continue,
                Ok(ReadLine::End) => return ended(last_status, lost_output),
                Ok(ReadLine::Interrupted) => {
                    // The read of the next line is still waiting on its own thread and would
                    // keep the process alive until the input ends, so the exit is made here.
                    let _ = std::io::stdout().flush();
                    std::process::exit(i32::from(exit_code(Outcome::Interrupted)));
                }
                Err(error) => {
                    // What cannot be read cannot be run, and neither can what comes after it.
                    set_log_output(Output::Stderr);
                    log_error(format!(
                        "the commands could not be read, so the rest of them were not run: \
                         {error:#}"
                    ));
                    return exit_code(Outcome::NotRun);
                }
            };
            if runs_nothing(&line) {
                continue;
            }
            match local_command(&line) {
                Some(LocalCommand::Exit(status)) => {
                    return ended(status.unwrap_or(last_status), lost_output);
                }
                // Only a person at a terminal asks the session; piped lines all go to the tool.
                Some(LocalCommand::Help) if at_terminal => {
                    log_preformatted(help_text(&session.tool, session.timeout, session.stoppable));
                    continue;
                }
                Some(LocalCommand::Tools) if at_terminal => {
                    self.print_tools(session, &completions).await;
                    continue;
                }
                _ => {}
            }

            let key = CallKey::fresh();
            let ticker = show_progress.then(|| {
                Ticker::start(
                    colorize.then_some((palette, loader)),
                    session.stoppable,
                    || crossterm::terminal::size().map_or(80, |(columns, _)| columns),
                )
            });
            let started = Instant::now();
            let cwd_before = session.cwd.clone();
            let shown = Shown::new(ticker.as_ref(), styled.is_some());
            let (mut submission, fingerprint) = self
                .submit(session, &line, &key, live_fingerprint, &shown)
                .await;
            // A Ctrl+C that found the screen behind, while the command ran, counts here.
            let unanswered = shown.unanswered_interrupts();
            let (last_byte, lost) = match shown.end(ctrl_c(unanswered >= 1)).await {
                Drained::Shown { last, lost } => (last, lost),
                Drained::Dropped(_) if !at_terminal => exit_for_dropped_output(),
                // The screen may still not read, and the report and the prompt go to it too. Like a
                // shell, the session waits for it; a second Ctrl+C leaves without a write.
                Drained::Dropped(writer) => {
                    if !writer.ended(ctrl_c(unanswered >= 2)).await {
                        exit_for_dropped_output();
                    }
                    (
                        None,
                        Some(std::io::Error::other("Ctrl+C dropped the rest of it")),
                    )
                }
            };
            // Ctrl+C came for a command that had already finished: its result is there to show.
            if at_terminal
                && matches!(submission, Submission::Interrupted(CancelOutcome::Finished))
                && let Some(result) = self.finished_result(session, &key).await
            {
                match styled {
                    Some(palette) => log_preformatted(look::finished(palette)),
                    None => logln(interrupted_message(
                        &CancelOutcome::Finished,
                        &session.agent,
                        session.timeout,
                    )),
                }
                submission = Submission::Completed(result);
            }
            last_elapsed = Some(started.elapsed());
            self.note_agent(session, fingerprint);
            let stopped = matches!(submission, Submission::Stopped(_));
            match submission {
                Submission::Completed(result) | Submission::Stopped(result) => {
                    session.busy.store(false, Ordering::Relaxed);
                    if let Some(error) = lost {
                        // Standard output is what failed, so this is said on standard error.
                        set_log_output(Output::Stderr);
                        log_error(format!(
                            "the command's output could not be written: {error}"
                        ));
                        lost_output = true;
                    }
                    if at_terminal {
                        end_line(last_byte, colorize);
                    }
                    last_status = result.exit_code;
                    session.cwd = result.cwd;
                    if stopped && !at_terminal {
                        // Ctrl+C ends piped input, as it does when it only stops the wait: the
                        // commands after the stopped one are not run.
                        return exit_code(Outcome::Interrupted);
                    }
                }
                Submission::Failed(
                    failure @ (CallFailure::Undecodable(_) | CallFailure::Unknown(_)),
                ) => {
                    // The directory the command ended in is unknown; never continue from a stale one.
                    self.report_failure(session, &failure, &key);
                    if matches!(failure, CallFailure::Unknown(_)) {
                        logln(
                            "The directory the command ended in is unknown, so the session ends.",
                        );
                        self.report_unknown(session, &key).await;
                    }
                    if at_terminal {
                        // Typed for the agent while the command ran; the shell this session
                        // returns to must not be handed it.
                        discard_typed_ahead();
                    }
                    return exit_code(Outcome::NotRun);
                }
                Submission::Failed(failure) => {
                    self.report_failure(session, &failure, &key);
                    last_status = exit_code(Outcome::NotRun);
                    if matches!(&failure, CallFailure::Named { name, .. } if name == "invalid-cwd")
                    {
                        // Piped commands were written for the directory they asked for, and
                        // nobody is there to read that it changed: none of them runs elsewhere.
                        if !at_terminal {
                            logln(
                                "The directory cannot be used, so the commands after this one \
                                 were not run.",
                            );
                            return last_status;
                        }
                        self.reset_cwd(session);
                    }
                }
                Submission::Interrupted(outcome) => {
                    self.report_interrupted(session, &key, &outcome, styled);
                    if !at_terminal {
                        return exit_code(Outcome::Interrupted);
                    }
                    if matches!(outcome, CancelOutcome::Running { .. }) {
                        // Helper scripts would wait behind the command that was left running.
                        session.busy.store(true, Ordering::Relaxed);
                    }
                    last_status = exit_code(Outcome::Interrupted);
                }
            }
            branch_stale |= git::changes_branch(&line, &cwd_before, &session.cwd);
            // Any command may have changed the agent's files or the session's directory.
            completions.command_finished(&session.cwd);
            if !history_failed && let Err(error) = input.sync_history() {
                history_failed = true;
                log_warn(format!("the command history could not be saved: {error}"));
            }
        }
    }

    /// What Golem says the agent is doing, how many commands wait on it, and its fingerprint.
    /// A read of the agent's metadata, not a call on the agent.
    async fn agent_state(&self, session: &Session) -> (Readiness, u64, Option<Uuid>) {
        let Some(agent) = &session.owner.agent_id else {
            return (Readiness::Unknown, 0, None);
        };
        let lookup = async {
            let clients = self.ctx.golem_clients().await.ok()?;
            clients
                .worker
                .get_worker_metadata(&session.owner.environment.environment_id.0, &agent.0, None)
                .await
                .ok()
        };
        match tokio::time::timeout(STATUS_WAIT, lookup).await {
            Ok(Some(metadata)) => (
                readiness(&metadata.status),
                metadata.pending_invocation_count,
                Some(metadata.fingerprint.0),
            ),
            _ => (Readiness::Unknown, 0, None),
        }
    }

    /// Submits one script from the remembered directory as a `run` call: a scalar one, or one
    /// through the live session when the tool can stop a command. With the outcome comes the
    /// fingerprint of the agent that answered, when one did; `fingerprint` is where a live call
    /// gets it. The command's output goes to `shown` as it arrives.
    async fn submit(
        &self,
        session: &Session,
        script: &str,
        key: &CallKey,
        fingerprint: LiveFingerprint,
        shown: &Shown<'_>,
    ) -> (Submission, Option<Uuid>) {
        let unbuilt = |reason: String| {
            let failure = CallFailure::Rpc(format!("cannot build the call: {reason}"));
            (Submission::Failed(failure), None)
        };
        let argv = run_argv(&session.cwd, session.timeout, script);
        let (command_path, input) = match argv::parse(&session.definition, &argv) {
            Ok(ParsedToolArguments::Invoke {
                command_path,
                input,
            }) => match ExternalTypedSchemaValue::try_from(*input) {
                Ok(input) => (command_path, input),
                Err(error) => return unbuilt(error.to_string()),
            },
            Ok(ParsedToolArguments::Help(_)) => {
                return unbuilt("the tool answered with its help".to_string());
            }
            Err(error) => return unbuilt(error),
        };
        let fingerprint = async {
            match fingerprint {
                LiveFingerprint::Known(fingerprint) => fingerprint,
                LiveFingerprint::Unread => self.agent_state(session).await.2,
            }
        };
        // Read next to the call, so the command starts at once. The result waits for this
        // read, which gives up after `STATUS_WAIT`.
        if session.stoppable {
            tokio::join!(
                self.submit_live(session, command_path, input, key, shown),
                fingerprint
            )
        } else {
            tokio::join!(
                self.submit_unstoppable(session, command_path, input, key, shown),
                fingerprint
            )
        }
    }

    /// Runs the call through the live session without stdin, for a tool that cannot stop a
    /// command. Ctrl+C stops waiting and cancels the call if it is still queued; the cancel
    /// needs the accepted key, so it waits for the acceptance first.
    async fn submit_unstoppable(
        &self,
        session: &Session,
        command_path: Vec<String>,
        input: ExternalTypedSchemaValue,
        key: &CallKey,
        shown: &Shown<'_>,
    ) -> Submission {
        let (give_up_tx, give_up_rx) = tokio::sync::oneshot::channel::<()>();
        let (mut stdout, mut stderr) = (shown.stdout(), shown.stderr());
        let call = live::run_live(
            &self.ctx,
            &session.owner,
            &session.tool,
            command_path,
            input,
            key,
            false,
            &mut stdout,
            &mut stderr,
            std::future::pending(),
            async {
                let _ = give_up_rx.await;
            },
        );
        tokio::pin!(call);
        let answer = tokio::select! {
            answer = &mut call => Some(answer),
            _ = tokio::signal::ctrl_c() => None,
        };
        let answer = match answer {
            Some(answer) => answer,
            None => {
                shown.interrupted();
                tokio::select! {
                    answer = &mut call => answer,
                    _ = tokio::time::timeout(CANCEL_WAIT, key.wait_accepted()) => {
                        let _ = give_up_tx.send(());
                        let _ = call.await;
                        return Submission::Interrupted(self.cancel(session, key).await);
                    }
                }
            }
        };
        match answer {
            Ok(result) => live_submission(decode_live_result(result), false),
            Err(error) => Submission::Failed(classify_live_error(error)),
        }
    }

    /// Runs the call through the live session. The first Ctrl+C asks the tool to stop the script
    /// and waits for the result; a second one, or no result in time, stops waiting as Ctrl+C
    /// does for a scalar call.
    async fn submit_live(
        &self,
        session: &Session,
        command_path: Vec<String>,
        input: ExternalTypedSchemaValue,
        key: &CallKey,
        shown: &Shown<'_>,
    ) -> Submission {
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (give_up_tx, give_up_rx) = tokio::sync::oneshot::channel::<()>();
        let (mut stdout, mut stderr) = (shown.stdout(), shown.stderr());
        let call = live::run_live(
            &self.ctx,
            &session.owner,
            &session.tool,
            command_path,
            input,
            key,
            true,
            &mut stdout,
            &mut stderr,
            async {
                let _ = stop_rx.await;
            },
            async {
                let _ = give_up_rx.await;
            },
        );
        tokio::pin!(call);
        // First Ctrl+C: ask for the stop. The call goes on to its result.
        let first = tokio::select! {
            answer = &mut call => Some(answer),
            _ = tokio::signal::ctrl_c() => None,
        };
        let (answer, stopped) = match first {
            Some(answer) => (answer, false),
            None => {
                shown.interrupted();
                let _ = stop_tx.send(());
                if let Some(ticker) = shown.ticker {
                    ticker.command_stopping();
                }
                // The stop reaches only a call that has started. A call that still waits in the
                // agent's queue is cancelled under its accepted key instead; that request does
                // nothing to a call that has started.
                let queued = async {
                    key.wait_accepted().await;
                    self.cancel(session, key).await
                };
                tokio::pin!(queued);
                let mut answered = false;
                let limit = tokio::time::sleep(CANCEL_WAIT);
                tokio::pin!(limit);
                let waited = loop {
                    tokio::select! {
                        answer = &mut call => break Some(answer),
                        outcome = &mut queued, if !answered => {
                            answered = true;
                            if matches!(outcome, CancelOutcome::Cancelled) {
                                let _ = give_up_tx.send(());
                                let _ = call.await;
                                return Submission::Interrupted(outcome);
                            }
                        }
                        _ = &mut limit => break None,
                        _ = tokio::signal::ctrl_c() => {
                            shown.interrupted();
                            break None;
                        }
                    }
                };
                match waited {
                    Some(answer) => (answer, true),
                    None => {
                        let _ = give_up_tx.send(());
                        let _ = call.await;
                        // As after a scalar call: a call that was still queued is cancelled.
                        return Submission::Interrupted(self.cancel(session, key).await);
                    }
                }
            }
        };
        match answer {
            Ok(result) => live_submission(decode_live_result(result), stopped),
            // A stop can cross the end of the command, and the service then ends the session
            // without the result. The result is there to look up. Without it, what the session
            // ended with says nothing about the command.
            Err(error) if stopped => match self.finished_result(session, key).await {
                Some(result) => live_submission(Ok(result), true),
                None => Submission::Failed(CallFailure::Unknown(error.to_string())),
            },
            Err(error) => Submission::Failed(classify_live_error(error)),
        }
    }

    /// The result of a call that has finished, looked up under its accepted key. `None` when it
    /// cannot be had in time, which leaves the lookup command to the user.
    async fn finished_result(&self, session: &Session, key: &CallKey) -> Option<BashResult> {
        let accepted = key.accepted()?;
        let clients = self.ctx.golem_clients().await.ok()?;
        let id = golem_common::model::OwnedInvocationId::new(session.owner.agent_id?, accepted)
            .to_string();
        let lookup = clients.invocation.get_invocation(
            &session.owner.environment.environment_id.0,
            &id,
            None,
        );
        let response = tokio::time::timeout(CANCEL_WAIT, lookup).await.ok()?.ok()?;
        let Some(golem_client::model::InvocationOutcome::Tool(result)) = response.result else {
            return None;
        };
        decode_result(Some(result.result)).ok()
    }

    /// Says so when another agent answers than the one the session started on: it was deleted
    /// and made again under the same name, and nothing of the old one is left.
    fn note_agent(&self, session: &mut Session, fingerprint: Option<Uuid>) {
        let Some(fingerprint) = fingerprint else {
            return;
        };
        if session
            .fingerprint
            .as_ref()
            .is_some_and(|known| *known != fingerprint)
        {
            log_warn(format!(
                "{} was deleted and made again since the last command. This is a new agent: \
                 the old one's files and directories are gone.",
                shown(&session.agent)
            ));
        }
        session.fingerprint = Some(fingerprint);
    }

    /// After an outcome nobody saw: when the agent has failed or is a sandbox, that is why and
    /// there is nothing to look up; otherwise how to look the result up later.
    async fn report_unknown(&self, session: &Session, key: &CallKey) {
        match self.agent_state(session).await.0 {
            Readiness::Failed => log_error(failed_agent_notice(&session.agent)),
            Readiness::Sandboxed => log_error(sandboxed_agent_notice(&session.agent)),
            _ => self.report_lookup(session, key),
        }
    }

    /// Asks Golem to cancel the call Ctrl+C stopped waiting for, and reads the answer.
    async fn cancel(&self, session: &Session, key: &CallKey) -> CancelOutcome {
        let request = cancel_call(&self.ctx, &session.owner, key);
        classify_cancel(match tokio::time::timeout(CANCEL_WAIT, request).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(error)) => Err(match error_response(&error) {
                Some((_, _, messages)) if !messages.is_empty() => messages.join("; "),
                Some((_, rendered, _)) => rendered,
                None => format!("{error:#}"),
            }),
            Err(_) => Err("no answer to the cancel request".to_string()),
        })
    }

    /// Bash refused the remembered directory before running anything: go back to where the
    /// session started, or to the agent's starting directory if that is the one refused.
    fn reset_cwd(&self, session: &mut Session) {
        session.cwd = if session.cwd == session.start_cwd {
            String::new()
        } else {
            session.start_cwd.clone()
        };
        let place = if session.cwd.is_empty() {
            "the agent's starting directory".to_string()
        } else {
            shown(&session.cwd).into_owned()
        };
        logln(format!("Continuing from {place}; the command was not run."));
    }

    fn report_failure(&self, session: &Session, failure: &CallFailure, key: &CallKey) {
        set_log_output(Output::Stderr);
        // These messages are the tool's and the server's words: the session writes them, so
        // nothing in them may act on the terminal.
        let tool = shown(&session.tool);
        match failure {
            CallFailure::Named { name, detail } => log_error(format!(
                "`{tool}` refused the command with `{}`: {}",
                shown(name),
                shown_message(detail)
            )),
            CallFailure::Denied(message) => {
                log_error(format!(
                    "the command was denied: {}",
                    shown_message(message)
                ));
            }
            CallFailure::Rpc(message) => {
                log_error(format!("the tool call failed: {}", shown_message(message)));
            }
            CallFailure::Unknown(message) => {
                log_error(format!(
                    "the tool call's outcome is unknown: {}",
                    shown_message(message)
                ));
            }
            CallFailure::Undecodable(message) => {
                log_error(format!(
                    "unexpected result from `{tool}`: {}",
                    shown_message(message)
                ));
                logln(match key.accepted() {
                    Some(accepted) => format!(
                        "The directory the command ended in is unknown, so the session ends. \
                         Invocation key: {}",
                        accepted
                    ),
                    None => "The directory the command ended in is unknown, so the session ends."
                        .to_string(),
                });
            }
        }
    }

    fn report_interrupted(
        &self,
        session: &Session,
        key: &CallKey,
        outcome: &CancelOutcome,
        styled: Option<Palette>,
    ) {
        set_log_output(Output::Stderr);
        match (outcome, styled) {
            (CancelOutcome::Cancelled, Some(palette)) => {
                log_preformatted(look::cancelled(palette));
            }
            (CancelOutcome::Running { error }, Some(palette)) => {
                log_preformatted(look::detached(
                    &session.agent,
                    &time_limit(session.timeout),
                    error.as_deref(),
                    palette,
                ));
            }
            (CancelOutcome::Finished, Some(palette)) => {
                log_preformatted(look::finished(palette));
            }
            _ => logln(interrupted_message(
                outcome,
                &session.agent,
                session.timeout,
            )),
        }
        // A result this session did not print can still be had.
        if !matches!(outcome, CancelOutcome::Cancelled) {
            self.report_lookup(session, key);
        }
    }

    /// Tells the user how to fetch the result of a command whose outcome this session did not
    /// see, without running it again.
    fn report_lookup(&self, session: &Session, key: &CallKey) {
        let Some(accepted) = key.accepted() else {
            logln(
                "The server did not say that it accepted the command, so its result cannot be \
                 looked up.",
            );
            return;
        };
        let Some(agent_id) = session.owner.agent_id else {
            return;
        };
        logln(format!(
            "To see its result later, run this from the same directory, with any other global \
             options this session used:\n  {}",
            lookup_command(
                &crate::command_name(),
                &self.global_args(),
                &agent_id.to_string(),
                &accepted.to_string(),
            )
        ));
    }

    /// `tools`: the tools bound to the session's agent.
    async fn print_tools(&self, session: &Session, completions: &Completions) {
        let tools = self.bound_tools(session, completions);
        let listed = tokio::select! {
            listed = tokio::time::timeout(TOOLS_WAIT, tools) => listed,
            _ = tokio::signal::ctrl_c() => {
                logln("Stopped waiting for the list of tools.");
                return;
            }
        };
        match listed {
            Ok(Ok(tools)) => log_preformatted(tools_listing(&tools)),
            Ok(Err(error)) => log_error(format!(
                "the tools could not be listed: {}",
                shown_message(&format!("{error:#}"))
            )),
            Err(_) => log_error(format!(
                "the tools could not be listed: no answer in {} seconds",
                TOOLS_WAIT.as_secs()
            )),
        }
    }

    /// The declaration name and summary of every tool registered in the agent's environment that
    /// bash on the agent runs as a command. Only the agent's own code, such as this bash, is
    /// limited to the tools bound to the agent: Golem describes any registered tool to an outside
    /// caller.
    async fn bound_tools(
        &self,
        session: &Session,
        completions: &Completions,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let tool_handler = self.ctx.tool_handler();
        // A helper script that got no answer in time marked the agent busy, and while it is
        // marked the command names are not fetched. The agent may be ready again by now.
        if completions.commands().is_none() && session.busy.load(Ordering::Relaxed) {
            let (readiness, _, _) = self.agent_state(session).await;
            if readiness == Readiness::Ready {
                session.busy.store(false, Ordering::Relaxed);
            }
        }
        let loader = completions.clone();
        let (registered, commands) = tokio::join!(
            tool_handler.registered_tool_names(&session.owner),
            tokio::task::spawn_blocking(move || loader.load_commands()),
        );
        let commands = commands?.ok_or_else(|| anyhow!("the agent did not list its commands"))?;
        let mut names: Vec<String> = registered?
            .into_iter()
            .filter(|name| commands.contains(name))
            .collect();
        names.sort();
        names.dedup();
        let described = futures_util::future::join_all(
            names
                .iter()
                .map(|name| tool_handler.describe_bound_tool(&session.owner, name)),
        )
        .await;

        let mut tools = Vec::new();
        let mut first_error = None;
        for (name, described) in names.into_iter().zip(described) {
            match described {
                Ok(described) => {
                    let summary = described
                        .definition
                        .commands
                        .nodes
                        .first()
                        .map(|root| root.doc.summary.clone())
                        .unwrap_or_default();
                    tools.push((name, summary));
                }
                // A tool whose description fails is left out.
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            // The session's own tool is bound, so finding none means the lookups failed.
            Some(error) if tools.is_empty() => Err(error),
            _ => Ok(tools),
        }
    }

    /// The global options that select this session's agent.
    fn global_args(&self) -> Vec<String> {
        let config_dir = self.ctx.config_dir();
        let default_config_dir = dirs::home_dir().map(|home| home.join(".golem"));
        global_args(
            (default_config_dir.as_deref() != Some(config_dir)).then_some(config_dir),
            self.ctx
                .explicit_profile_name()
                .map(|profile| profile.0.as_str()),
            self.ctx.global_environment_selector(),
        )
    }
}

/// Names the failure of `describe_tool` so an absent binding, a permission denial and a missing
/// agent read differently.
fn describe_failure(error: anyhow::Error, agent: &str, tool: &str) -> anyhow::Error {
    let Some((status, rendered, messages)) = error_response(&error) else {
        return error;
    };
    let unbound = messages
        .iter()
        .any(|message| message.contains("is not bound") || message.contains("is not registered"));
    match status {
        403 => anyhow!("permission denied: {rendered}"),
        404 => anyhow!("not found: {rendered}"),
        _ if unbound => anyhow!("`{tool}` is not bound to {agent}: {rendered}"),
        _ => error,
    }
}

/// What the decoded answer of a live call is to the session. A result that arrives after Ctrl+C
/// asked for the stop is the stopped command's.
fn live_submission(decoded: Result<BashResult, CallFailure>, stopped: bool) -> Submission {
    match decoded {
        Ok(result) if stopped => Submission::Stopped(result),
        Ok(result) => Submission::Completed(result),
        Err(failure) => Submission::Failed(failure),
    }
}

fn error_response(error: &anyhow::Error) -> Option<(u16, String, Vec<String>)> {
    let service_error = error.downcast_ref::<ServiceError>()?;
    match &service_error.kind {
        ServiceErrorKind::ErrorResponse(response) => Some((
            response.status_code,
            service_error.render(),
            response.errors.clone(),
        )),
        _ => None,
    }
}

/// Where a command's output goes while it runs: the process's stdout and stderr, unchanged
/// unless `dim_stderr` marks stderr at an interactive prompt. The first byte erases the running
/// line, so that nothing is drawn over the output.
///
/// A thread of its own writes the output, so a screen or pipe that does not read never holds the
/// task that also waits for Ctrl+C. A write of the command waits only while [`SHOWN_QUEUE`]
/// pieces wait for that thread. That thread also erases the running line, before the first byte.
struct Shown<'a> {
    ticker: Option<&'a Ticker>,
    pieces: tokio::sync::mpsc::Sender<Piece>,
    written: tokio::sync::oneshot::Receiver<(Option<u8>, Option<std::io::Error>)>,
    writer: std::thread::JoinHandle<()>,
    /// Set when the rest of the output is to be dropped.
    dropped: Arc<AtomicBool>,
    progress: Arc<Progress>,
    /// For each Ctrl+C that came while output waited for the screen: how many pieces the writer
    /// had finished with then.
    interrupts: std::sync::Mutex<Vec<usize>>,
}

/// How far the output of a command has got: the pieces given to the writer, and the pieces it
/// has finished with.
#[derive(Default)]
struct Progress {
    sent: AtomicUsize,
    finished: AtomicUsize,
}

/// How many pieces of a command's output may wait for the screen before the command's next
/// write waits.
const SHOWN_QUEUE: usize = 16;

/// One chunk of a command's output, on its way to the screen.
enum Piece {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

/// How the output of a command ended.
enum Drained {
    /// All of the output reached the screen, unless a write failed. `last` is the last byte
    /// written, and `lost` the error that lost the rest of the output.
    Shown {
        last: Option<u8>,
        lost: Option<std::io::Error>,
    },
    /// The interrupt came while output still waited for the screen, and the rest was dropped.
    /// The writer can still be in the write it was in.
    Dropped(Retiring),
}

/// A writer that drops the rest of the output, but can still be in one write that the screen
/// does not take.
struct Retiring(tokio::sync::oneshot::Receiver<(Option<u8>, Option<std::io::Error>)>);

impl Retiring {
    /// Waits until the writer has let go of the screen, or until `interrupt` comes first.
    /// Returns whether the writer let go.
    async fn ended(self, interrupt: impl Future<Output = ()>) -> bool {
        tokio::select! {
            biased;
            _ = self.0 => true,
            () = interrupt => false,
        }
    }
}

impl<'a> Shown<'a> {
    fn new(ticker: Option<&'a Ticker>, dim_stderr: bool) -> Self {
        Self::writing_to(ticker, dim_stderr, std::io::stdout(), std::io::stderr())
    }

    fn writing_to(
        ticker: Option<&'a Ticker>,
        dim_stderr: bool,
        stdout: impl Write + Send + 'static,
        stderr: impl Write + Send + 'static,
    ) -> Self {
        let (pieces, received) = tokio::sync::mpsc::channel(SHOWN_QUEUE);
        let (done, written) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Progress::default());
        let drawing = ticker.map(Ticker::hand_over);
        let writer = std::thread::spawn({
            let dropped = dropped.clone();
            let progress = progress.clone();
            move || {
                let _ = done.send(show(
                    received, drawing, &dropped, &progress, dim_stderr, stdout, stderr,
                ));
            }
        });
        Self {
            ticker,
            pieces,
            written,
            writer,
            dropped,
            progress,
            interrupts: std::sync::Mutex::default(),
        }
    }

    /// Notes a Ctrl+C that came while the command ran. The drain answers it at once if output
    /// waited for the screen then and the screen has taken none of it since.
    fn interrupted(&self) {
        let finished = self.progress.finished.load(Ordering::SeqCst);
        if self.progress.sent.load(Ordering::SeqCst) > finished {
            self.interrupts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(finished);
        }
    }

    /// How many of the Ctrl+C presses that came while the command ran found the screen behind,
    /// with nothing taken since.
    fn unanswered_interrupts(&self) -> usize {
        let finished = self.progress.finished.load(Ordering::SeqCst);
        self.interrupts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|then| **then == finished)
            .count()
    }

    fn stdout(&self) -> ShownStream {
        self.stream(false)
    }

    fn stderr(&self) -> ShownStream {
        self.stream(true)
    }

    fn stream(&self, stderr: bool) -> ShownStream {
        ShownStream {
            stderr,
            pieces: tokio_util::sync::PollSender::new(self.pieces.clone()),
            progress: self.progress.clone(),
        }
    }

    /// Waits until the output is on the screen, or until `interrupt` comes first. Then the rest
    /// of the output is dropped: the writer ends after the write it is in, if any.
    async fn end(self, interrupt: impl Future<Output = ()>) -> Drained {
        let Self {
            pieces,
            mut written,
            writer,
            dropped,
            ..
        } = self;
        drop(pieces);
        tokio::select! {
            biased;
            result = &mut written => match result {
                Ok((last, lost)) => Drained::Shown { last, lost },
                // The writer panicked before it could answer.
                Err(_) => std::panic::resume_unwind(
                    writer.join().expect_err("the writer ended without its result"),
                ),
            },
            () = interrupt => {
                dropped.store(true, Ordering::Relaxed);
                Drained::Dropped(Retiring(written))
            }
        }
    }
}

/// Ctrl+C, as the interrupt of [`Shown::end`] and [`Retiring::ended`]: at once when it `came`
/// already, otherwise the next one.
async fn ctrl_c(came: bool) {
    if !came {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Writes each piece as it comes, once `drawing` is erased. Returns the last byte written, on
/// either stream, and the first write that failed; the rest of the output is then dropped. A
/// reader that has gone, as with `| head`, drops the rest unreported, and so does `dropped`.
fn show(
    mut pieces: tokio::sync::mpsc::Receiver<Piece>,
    mut drawing: Option<Drawing>,
    dropped: &AtomicBool,
    progress: &Progress,
    dim_stderr: bool,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> (Option<u8>, Option<std::io::Error>) {
    fn write_to(out: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        out.write_all(bytes).and_then(|()| out.flush())
    }
    let mut dimming = Dimming::default();
    let mut last = None;
    let mut lost = None;
    let mut closed = false;
    while let Some(piece) = pieces.blocking_recv() {
        if let Some(drawing) = drawing.take() {
            drawing.finish();
        }
        if dropped.load(Ordering::Relaxed) {
            break;
        }
        if closed || lost.is_some() {
            progress.finished.fetch_add(1, Ordering::SeqCst);
            continue;
        }
        let (written, chunk) = match &piece {
            Piece::Stdout(chunk) => (
                write_to(&mut stderr, dimming.end()).and_then(|()| write_to(&mut stdout, chunk)),
                chunk,
            ),
            Piece::Stderr(chunk) => {
                let text = if dim_stderr {
                    dimming.stderr(chunk)
                } else {
                    chunk.into()
                };
                (write_to(&mut stderr, &text), chunk)
            }
        };
        match written {
            Ok(()) => last = chunk.last().copied().or(last),
            Err(error) if is_closed_pipe(&error) => {
                closed = true;
                end_for_closed_output();
            }
            Err(error) => lost = Some(error),
        }
        progress.finished.fetch_add(1, Ordering::SeqCst);
    }
    if let Some(drawing) = drawing {
        drawing.finish();
    }
    if !closed && lost.is_none() {
        let _ = write_to(&mut stderr, dimming.end());
    }
    (last, lost)
}

/// One stream of [`Shown`]. A write never fails: a failure is kept for the end of the command,
/// so that the command still runs to its result.
struct ShownStream {
    stderr: bool,
    pieces: tokio_util::sync::PollSender<Piece>,
    progress: Arc<Progress>,
}

impl tokio::io::AsyncWrite for ShownStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        chunk: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if chunk.is_empty() {
            return std::task::Poll::Ready(Ok(0));
        }
        // A full queue waits here, so that the task goes on polling the stop.
        if std::task::ready!(self.pieces.poll_reserve(cx)).is_ok() {
            let piece = if self.stderr {
                Piece::Stderr(chunk.to_vec())
            } else {
                Piece::Stdout(chunk.to_vec())
            };
            // Counted before the writer can finish with it.
            self.progress.sent.fetch_add(1, Ordering::SeqCst);
            if self.pieces.send_item(piece).is_err() {
                self.progress.sent.fetch_sub(1, Ordering::SeqCst);
            }
        }
        std::task::Poll::Ready(Ok(chunk.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Ctrl+C dropped output that waited for a screen or pipe that does not read. Nothing is flushed
/// on the way out: the writer of the output can still hold stdout, in a write that does not end.
fn exit_for_dropped_output() -> ! {
    std::process::exit(i32::from(exit_code(Outcome::Interrupted)))
}

/// The script ran, but not all of its output could be written. That is this process failing,
/// so it says so and does not exit 0.
fn output_lost(status: u8, error: &std::io::Error) -> u8 {
    set_log_output(Output::Stderr);
    log_error(format!(
        "the command's output could not be written: {error}"
    ));
    ended(status, true)
}

/// Throws away what was typed and not yet read. A session that ends by itself would otherwise
/// leave it to the shell it returns to, which would run it there.
#[cfg(unix)]
mod terminal {
    use std::time::Duration;

    /// How often a waiting prompt checks that its terminal is still there.
    const TERMINAL_CHECK: Duration = Duration::from_millis(500);

    pub(super) fn discard_typed_ahead() {
        if let Ok(stdin) = crate::command_handler::interactive::stdin("typed-ahead input") {
            let _ = rustix::termios::tcflush(stdin, rustix::termios::QueueSelector::IFlush);
        }
    }

    /// Completes once the terminal on stdin has gone. The line editor does not notice that by
    /// itself and would read end-of-input in a loop.
    pub(super) async fn terminal_gone() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        loop {
            tokio::time::sleep(TERMINAL_CHECK).await;
            let Ok(stdin) = crate::command_handler::interactive::stdin("the terminal") else {
                return;
            };
            // Asking for input as well: some systems report a hang-up only with a request.
            let mut waiting = [PollFd::new(&stdin, PollFlags::IN)];
            let at_once = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            if poll(&mut waiting, Some(&at_once)).is_ok()
                && waiting[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL)
            {
                return;
            }
        }
    }
}

#[cfg(not(unix))]
mod terminal {
    pub(super) fn discard_typed_ahead() {}
    pub(super) async fn terminal_gone() {
        std::future::pending().await
    }
}

use terminal::{discard_typed_ahead, terminal_gone};

/// Moves to a new line when the output did not end with one, so the prompt starts on its own
/// line; a dim `⏎` marks where the newline was added. `last` is the last byte written.
fn end_line(last: Option<u8>, colorize: bool) {
    if last.is_none_or(|byte| byte == b'\n') {
        return;
    }
    let marker = if colorize {
        Color::DarkGray.paint("\u{23ce}").to_string()
    } else {
        "\u{23ce}".to_string()
    };
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{marker}");
    let _ = stderr.flush();
}

fn paint(colorize: bool, part: PromptPart, text: &str) -> String {
    if !colorize {
        return text.to_string();
    }
    match part {
        PromptPart::Agent => Color::Cyan.bold().paint(text),
        PromptPart::Cwd => Color::Blue.paint(text),
        PromptPart::Status | PromptPart::Marker { ok: false } => Color::Red.paint(text),
        PromptPart::Marker { ok: true } => Color::Green.paint(text),
    }
    .to_string()
}

/// What an agent's status means for the next command.
fn readiness(status: &AgentStatus) -> Readiness {
    match status {
        AgentStatus::Idle => Readiness::Ready,
        AgentStatus::Running
        | AgentStatus::Suspended
        | AgentStatus::Interrupted
        | AgentStatus::Retrying => Readiness::Busy,
        AgentStatus::Failed | AgentStatus::Exited => Readiness::Failed,
        AgentStatus::Sandboxed => Readiness::Sandboxed,
    }
}

enum Input {
    /// A terminal: the editor, taken out while a blocking read runs.
    Editor(Option<Box<Reedline>>),
    /// Plain lines, gathered into whole commands, after the prompt when `prompt` is set.
    Lines {
        lines: Lines<BufReader<Stdin>>,
        prompt: bool,
        gathered: Gathered,
        /// How many lines were read, to say where reading failed.
        read: usize,
    },
}

/// The prompt of one read.
struct PromptText {
    /// What the line editor draws.
    editor: SshPrompt,
    /// The prompt as one line, for input without the editor.
    line: String,
    /// Whether an empty line sets the editor's prompt apart from what is above it.
    spaced: bool,
}

enum ReadLine {
    Line(String),
    /// Ctrl+C cleared the line.
    Cancelled,
    /// Ctrl+D or end of input.
    End,
    /// Ctrl+C while piped input was awaited: there is no line to clear, so the session ends.
    Interrupted,
}

impl Input {
    fn lines(prompt: bool) -> anyhow::Result<Self> {
        Ok(Input::Lines {
            lines: BufReader::new(crate::command_handler::interactive::async_stdin(
                "the commands",
            )?)
            .lines(),
            prompt,
            gathered: Gathered::default(),
            read: 0,
        })
    }

    fn is_editor(&self) -> bool {
        matches!(self, Input::Editor(_))
    }

    /// Writes the editor's history to its file.
    fn sync_history(&mut self) -> std::io::Result<()> {
        match self {
            Input::Editor(Some(editor)) => editor.sync_history(),
            _ => Ok(()),
        }
    }

    async fn read(&mut self, prompt: PromptText) -> anyhow::Result<ReadLine> {
        let PromptText {
            editor: shown,
            line: prompt,
            spaced,
        } = prompt;
        if let Input::Editor(slot) = self {
            let mut editor = slot
                .take()
                .expect("the editor is returned after every read");
            if spaced {
                let _ = writeln!(std::io::stderr().lock());
            }
            let reading = tokio::task::spawn_blocking(move || {
                let signal = editor.read_line(&shown);
                (editor, signal)
            });
            let (editor, signal) = tokio::select! {
                read = reading => read?,
                // With the terminal gone nobody can type, and the editor would spin on its
                // closed input. The exit is what the hang-up signal does when it is not ignored.
                _ = terminal_gone() => std::process::exit(129),
            };
            *slot = Some(editor);
            match signal {
                Ok(Signal::Success(line)) => return Ok(ReadLine::Line(line)),
                Ok(Signal::CtrlD) => return Ok(ReadLine::End),
                Ok(_) => return Ok(ReadLine::Cancelled),
                // Typically the terminal did not answer the editor's cursor-position query.
                // Keep the session, with plain line input from here on.
                Err(error) => {
                    debug!(error = %error, "line editor failed; reading plain lines");
                    *self = Input::lines(true)?;
                }
            }
        }
        let Input::Lines {
            lines,
            prompt: show_prompt,
            gathered,
            read,
        } = self
        else {
            unreachable!("the editor either returned or was replaced")
        };
        loop {
            if *show_prompt {
                let mut stderr = std::io::stderr().lock();
                // A command that goes on has the marker the editor would show.
                let _ = if gathered.is_empty() {
                    write!(stderr, "{prompt}")
                } else {
                    write!(stderr, "{PLAIN_CONTINUATION}")
                };
                let _ = stderr.flush();
            }
            let line = tokio::select! {
                line = lines.next_line() => line,
                // The session answers Ctrl+C itself, so waiting for a line has to as well.
                _ = tokio::signal::ctrl_c() => {
                    if !*show_prompt {
                        return Ok(ReadLine::Interrupted);
                    }
                    // At a prompt it clears the line, as in the editor.
                    *gathered = Gathered::default();
                    let _ = writeln!(std::io::stderr().lock());
                    return Ok(ReadLine::Cancelled);
                }
            };
            let line = match line {
                Ok(Some(line)) => line,
                // Input that ends inside a command: bash is given what there is and reports it.
                Ok(None) => return Ok(gathered.finish().map_or(ReadLine::End, ReadLine::Line)),
                Err(error) => return Err(anyhow!("line {}: {error}", *read + 1)),
            };
            *read += 1;
            // Without the editor, a late answer to its cursor-position query arrives as input.
            let line = if *show_prompt {
                strip_cursor_reports(&line)
            } else {
                line
            };
            if let Some(command) = gathered.push(&line) {
                return Ok(ReadLine::Line(command));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::contract::{BashResult, CallFailure};
    use super::{
        Drained, Readiness, Retiring, SHOWN_QUEUE, Shown, Submission, live_submission, readiness,
        within,
    };
    use crate::command::{GolemCliCommand, GolemCliSubcommand};
    use clap::Parser;
    use std::cell::Cell;
    use std::time::Duration;
    use test_r::test;

    /// A screen that does not read: its first write waits until the test opens it.
    struct Blocked {
        open: std::sync::mpsc::Receiver<()>,
        opened: bool,
        started: std::sync::mpsc::Sender<()>,
        ended: std::sync::mpsc::Sender<()>,
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    /// The test's side of a [`Blocked`] screen: it opens the screen, and hears when the first
    /// write has started and when the writer has let go of the screen.
    struct Gate {
        open: std::sync::mpsc::Sender<()>,
        started: std::sync::mpsc::Receiver<()>,
        ended: std::sync::mpsc::Receiver<()>,
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    fn blocked() -> (Blocked, Gate) {
        let (open, opened) = std::sync::mpsc::channel();
        let (started, has_started) = std::sync::mpsc::channel();
        let (ended, has_ended) = std::sync::mpsc::channel();
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let screen = Blocked {
            open: opened,
            opened: false,
            started,
            ended,
            written: written.clone(),
        };
        let gate = Gate {
            open,
            started: has_started,
            ended: has_ended,
            written,
        };
        (screen, gate)
    }

    impl std::io::Write for Blocked {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if !self.opened {
                let _ = self.started.send(());
                let _ = self.open.recv();
                self.opened = true;
            }
            self.written.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Drop for Blocked {
        fn drop(&mut self) {
            let _ = self.ended.send(());
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    /// A screen that does not read makes the command's writes wait once the queue is full,
    /// instead of blocking the task that also waits for Ctrl+C. Once the screen reads again,
    /// all of the output reaches it, in order.
    #[test]
    fn a_blocked_screen_makes_a_write_wait_instead_of_blocking_the_task() {
        use tokio::io::AsyncWrite;
        let (screen, gate) = blocked();
        let shown = Shown::writing_to(None, false, screen, std::io::sink());
        let mut stdout = shown.stdout();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut accepted = 0u8;
        let waited = loop {
            match std::pin::Pin::new(&mut stdout).poll_write(&mut cx, &[accepted]) {
                std::task::Poll::Pending => break true,
                std::task::Poll::Ready(result) => assert_eq!(result.unwrap(), 1),
            }
            accepted += 1;
            if usize::from(accepted) > 2 * SHOWN_QUEUE {
                break false;
            }
        };
        assert!(waited, "a write never waited for the blocked screen");
        assert!(
            usize::from(accepted) <= SHOWN_QUEUE + 1,
            "{accepted} writes were accepted"
        );
        drop(stdout);
        gate.open.send(()).unwrap();
        let Drained::Shown { last, lost } = runtime().block_on(shown.end(std::future::pending()))
        else {
            panic!("the output was dropped without an interrupt");
        };
        assert!(lost.is_none());
        assert_eq!(last, Some(accepted - 1));
        assert_eq!(
            *gate.written.lock().unwrap(),
            (0..accepted).collect::<Vec<_>>()
        );
    }

    /// Output for a blocked screen, with the writer inside its first write: the `Retiring`
    /// writer that an interrupt leaves.
    fn dropped_while_blocked(
        runtime: &tokio::runtime::Runtime,
        gate: &Gate,
        screen: Blocked,
    ) -> Retiring {
        use tokio::io::AsyncWriteExt;
        let shown = Shown::writing_to(None, false, screen, std::io::sink());
        runtime.block_on(async {
            let mut stdout = shown.stdout();
            stdout.write_all(b"shown").await.unwrap();
            stdout.write_all(b"dropped").await.unwrap();
        });
        gate.started.recv_timeout(Duration::from_secs(10)).unwrap();
        match runtime.block_on(shown.end(async {})) {
            Drained::Dropped(writer) => writer,
            Drained::Shown { .. } => panic!("the blocked screen took all of the output"),
        }
    }

    /// An interrupt while output still waits for a screen that does not read ends the wait at
    /// once. Once the screen reads again, the writer finishes the write it is in, drops the rest
    /// and lets go of the screen, and the wait for it ends.
    #[test]
    fn an_interrupt_drops_the_output_that_waits_for_a_blocked_screen() {
        let runtime = runtime();
        let (screen, gate) = blocked();
        let writer = dropped_while_blocked(&runtime, &gate, screen);
        gate.open.send(()).unwrap();
        assert!(runtime.block_on(writer.ended(std::future::pending())));
        gate.ended.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(*gate.written.lock().unwrap(), b"shown");
    }

    /// A second interrupt ends the wait for a writer whose screen still does not read.
    #[test]
    fn a_second_interrupt_gives_up_a_writer_that_the_screen_still_holds() {
        let runtime = runtime();
        let (screen, gate) = blocked();
        let writer = dropped_while_blocked(&runtime, &gate, screen);
        assert!(!runtime.block_on(writer.ended(async {})));
        assert!(gate.written.lock().unwrap().is_empty());
        gate.open.send(()).unwrap();
        gate.ended.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    /// A Ctrl+C while the command runs is left for the drain to answer only when output waits
    /// for the screen then, and only until the screen takes some of it.
    #[test]
    fn a_ctrl_c_is_left_for_the_drain_while_the_screen_takes_nothing() {
        use tokio::io::AsyncWriteExt;
        let runtime = runtime();
        let (screen, gate) = blocked();
        let shown = Shown::writing_to(None, false, screen, std::io::sink());
        shown.interrupted();
        assert_eq!(shown.unanswered_interrupts(), 0, "no output waited");
        runtime.block_on(async {
            let mut stdout = shown.stdout();
            stdout.write_all(b"held").await.unwrap();
            stdout.write_all(b"next").await.unwrap();
        });
        gate.started.recv_timeout(Duration::from_secs(10)).unwrap();
        shown.interrupted();
        shown.interrupted();
        assert_eq!(shown.unanswered_interrupts(), 2);
        gate.open.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while shown.unanswered_interrupts() != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the screen took no output"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let Drained::Shown { lost, .. } = runtime.block_on(shown.end(std::future::pending()))
        else {
            panic!("the output was dropped without an interrupt");
        };
        assert!(lost.is_none());
        assert_eq!(*gate.written.lock().unwrap(), b"heldnext");
    }

    #[test]
    fn a_call_that_does_not_answer_in_time_is_given_up() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        let gave_up = Cell::new(false);
        let late: Option<()> = runtime.block_on(within(
            Duration::from_millis(20),
            std::future::pending(),
            async { gave_up.set(true) },
        ));
        assert_eq!(late, None);
        assert!(gave_up.get());

        let gave_up = Cell::new(false);
        let prompt = runtime.block_on(within(Duration::from_secs(30), async { 7 }, async {
            gave_up.set(true)
        }));
        assert_eq!(prompt, Some(7));
        assert!(!gave_up.get());
    }

    #[test]
    fn an_agents_status_says_whether_the_next_command_can_run() {
        use golem_common::model::AgentStatus;
        for (status, expected) in [
            (AgentStatus::Idle, Readiness::Ready),
            (AgentStatus::Running, Readiness::Busy),
            (AgentStatus::Suspended, Readiness::Busy),
            (AgentStatus::Interrupted, Readiness::Busy),
            (AgentStatus::Retrying, Readiness::Busy),
            (AgentStatus::Failed, Readiness::Failed),
            (AgentStatus::Exited, Readiness::Failed),
            (AgentStatus::Sandboxed, Readiness::Sandboxed),
        ] {
            assert_eq!(readiness(&status), expected, "{status:?}");
        }
    }

    fn result(exit_code: u8) -> BashResult {
        BashResult {
            exit_code,
            cwd: "/tmp".to_string(),
        }
    }

    #[test]
    fn a_result_that_arrives_after_ctrl_c_asked_for_the_stop_is_the_stopped_commands() {
        // Whatever its status: the script may have ended by itself at that moment.
        for exit_code in [130, 0] {
            assert!(matches!(
                live_submission(Ok(result(exit_code)), true),
                Submission::Stopped(stopped) if stopped == result(exit_code)
            ));
        }
        assert!(matches!(
            live_submission(Ok(result(130)), false),
            Submission::Completed(completed) if completed == result(130)
        ));
        // A failed call is one with or without the stop.
        for stopped in [false, true] {
            assert!(matches!(
                live_submission(Err(CallFailure::Denied("no".to_string())), stopped),
                Submission::Failed(CallFailure::Denied(_))
            ));
        }
    }

    #[test]
    fn a_command_script_may_start_with_a_dash() {
        let parsed = GolemCliCommand::try_parse_from(["golem-cli", "ssh", "A(\"a\")", "-c", "-x"])
            .expect("a script starting with a dash is a value");
        let GolemCliSubcommand::Ssh { command, .. } = parsed.subcommand else {
            panic!("expected the ssh subcommand");
        };
        assert_eq!(command.as_deref(), Some("-x"));
    }
}
