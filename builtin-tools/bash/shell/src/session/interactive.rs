//! An interactive session: one shell that reads its commands from the session's input, as
//! `bash -i` reads them from a pipe, and keeps its state from one command to the next.
use std::sync::LazyLock;

use brush_core::builtins::{BoxFuture, CommandExecuteFunc};
use brush_core::{
    CommandArg, ExecutionContext, ExecutionControlFlow, ExecutionParameters, ExecutionResult,
    SourceInfo,
};

use super::{AgentIdentity, Session, SessionInput, SessionOutput, prompt, stateless};

/// The status of a session whose input hung up: a shell that SIGHUP ended.
const HUNG_UP: u8 = 128 + 1;

/// The `exit` builtin as Brush runs it.
static EXIT: LazyLock<CommandExecuteFunc<brush_core::extensions::DefaultShellExtensions>> =
    LazyLock::new(|| {
        brush_builtins::default_builtins(brush_builtins::BuiltinSet::BashMode)["exit"].execute_func
    });

impl Session {
    /// Turns the shell `build` made interactive into a session's: no job control, no `!`
    /// history expansion and no line editing, as 2.3 has none; history in memory only; and the
    /// default prompt that names the agent.
    pub(super) fn enable_interactive_mode(&mut self) -> Result<(), brush_core::Error> {
        let options = self.shell.options_mut();
        options.enable_job_control = false;
        options.enable_bang_style_history_substitution = false;
        options.emacs_mode = false;
        // History stays in the session: there is no file to load it from or save it to.
        self.shell.env_mut().unset("HISTFILE")?;
        // Without `PS1` the session writes the prompt that names the agent.
        self.shell.env_mut().unset("PS1")?;
        if let Some(registration) = self.shell.builtin_mut("exit") {
            registration.execute_func = exit;
        }
        Ok(())
    }

    /// Runs the session until its shell exits or its input ends: writes the prompt, reads a
    /// command (with the continuation prompt for each further line it needs), and runs it, which
    /// writes its output as it runs. The command that runs reads what follows it on `input`. At
    /// the end of the input, or at an end of input on an empty line, the shell exits with the last
    /// command's status, after `exit` on stderr, as bash does; when the input hung up, it exits as
    /// bash does on SIGHUP. Control items (see [`Session::set_control`]) act on the session from
    /// start to end. Returns the status the shell exits with. Once a reader has gone, the session
    /// goes on without writing to it, as bash does when its terminal has gone.
    pub async fn interact(
        &mut self,
        input: SessionInput,
        identity: &AgentIdentity,
        output: &mut impl SessionOutput,
    ) -> u8 {
        self.input = Some(input.clone());
        #[cfg(target_arch = "wasm32")]
        if let Some(items) = self.control.take() {
            let follow =
                super::control::follow(items, self.shell.processes().clone(), Some(input.clone()));
            let shell = self.read_and_run(input, identity, output);
            return match futures::future::select(std::pin::pin!(follow), std::pin::pin!(shell))
                .await
            {
                futures::future::Either::Left((never, _)) => match never {},
                futures::future::Either::Right((status, _)) => status,
            };
        }
        self.read_and_run(input, identity, output).await
    }

    async fn read_and_run(
        &mut self,
        input: SessionInput,
        identity: &AgentIdentity,
        output: &mut impl SessionOutput,
    ) -> u8 {
        let _ = self.shell.start_interactive_session();
        loop {
            let prompt = self.prompt(identity).await;
            let _ = output.stdout(prompt.into_bytes()).await;
            let mut command = String::new();
            let mut at_end = false;
            loop {
                let Some(line) = input.read_line().await else {
                    at_end = true;
                    break;
                };
                command.push_str(&String::from_utf8_lossy(&line));
                if !self.needs_more_input(&command) {
                    break;
                }
                let continuation = self.shell.compose_continuation_prompt().await;
                let _ = output
                    .stdout(continuation.unwrap_or_default().into_bytes())
                    .await;
            }
            if !command.is_empty() {
                let _ = self.shell.add_to_history(&command);
                let lines = command.lines().count().max(1);
                input.line_started();
                let exit_code = self.run_with_output(&command, output).await;
                input.line_ended();
                self.shell.increment_interactive_line_offset(lines);
                if self.ended {
                    return exit_code;
                }
            }
            if at_end {
                // A hang-up ends bash -i without `exit` on stderr: it runs the EXIT trap and dies
                // of SIGHUP.
                let hung_up = input.hung_up();
                if !hung_up {
                    let _ = output.stderr(b"exit\n".to_vec()).await;
                }
                self.ended = true;
                let exit_code = self.run_with_output("", output).await;
                return if hung_up { HUNG_UP } else { exit_code };
            }
        }
    }

    /// Runs one command the session read, as `bash -i` runs it: an error ends the command, not the
    /// shell; `exit`, `exec` and `set -e` end the shell, which then runs its EXIT trap. Once the
    /// session's input has ended, the shell exits with the last command's status.
    pub(super) async fn evaluate_line(
        &mut self,
        command: &str,
        here_document_warnings: &str,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, brush_core::Error> {
        let result = if self.ended {
            let mut result = ExecutionResult::new(self.shell.last_exit_status());
            result.next_control_flow = ExecutionControlFlow::ExitShell;
            Ok(result)
        } else if here_document_warnings.is_empty() {
            self.shell
                .run_string(command.to_owned(), &SourceInfo::from("main"), params)
                .await
        } else {
            self.run_warning_of_here_documents(command, here_document_warnings, params)
                .await
        };
        if result.as_ref().is_ok_and(ExecutionResult::is_exit) {
            self.ended = true;
            return self.shell.exit_with_trap(result).await;
        }
        result
    }

    /// `PS1` expanded, or the default prompt that names the agent when `PS1` is unset.
    async fn prompt(&mut self, identity: &AgentIdentity) -> String {
        if self.shell.env().is_set("PS1") {
            return self.shell.compose_prompt().await.unwrap_or_default();
        }
        let home = self.shell.env_str("HOME").map(|home| home.into_owned());
        prompt::default_prompt(identity, self.cwd(), home.as_deref())
    }

    /// Whether `input` is an incomplete command, so the session reads another line before it
    /// runs it: an open quote, construct or here-document, or a trailing line continuation.
    fn needs_more_input(&self, input: &str) -> bool {
        // Text nested too deeply to parse safely is complete: validation refuses it.
        if stateless::too_deep_to_parse(input) {
            return false;
        }
        match self.shell.parse_string(input) {
            Err(brush_parser::ParseError::Tokenizing { inner, .. }) if inner.is_incomplete() => {
                true
            }
            Err(brush_parser::ParseError::ParsingAtEndOfInput) => true,
            Err(_) => false,
            Ok(_) => self.ends_with_line_continuation(input),
        }
    }

    /// Whether `input` ends with a backslash-newline that continues the line. The tokenizer drops
    /// one at the end of its input, and keeps a backslash that ends its input in the last word, so
    /// the text is tokenized again without the newline: a last word that reaches the end and ends
    /// in an unescaped backslash is a continuation. A backslash in a comment is not.
    fn ends_with_line_continuation(&self, input: &str) -> bool {
        let Some(truncated) = input.strip_suffix('\n') else {
            return false;
        };
        if !truncated.ends_with('\\') {
            return false;
        }
        let Ok(tokens) = brush_parser::tokenize_str(truncated) else {
            return false;
        };
        matches!(
            tokens.last(),
            Some(brush_parser::Token::Word(word, span))
                if span.end.index == truncated.chars().count()
                    && word.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1
        )
    }
}

/// `exit` in a session: the shell process itself writes `exit` on stderr as it exits, as an
/// interactive bash does; a subshell, a substitution and a child shell (`bash -c`, which starts
/// with the options of a shell that is not interactive) do not.
fn exit(
    context: ExecutionContext<'_>,
    args: Vec<CommandArg>,
) -> BoxFuture<'_, Result<ExecutionResult, brush_core::Error>> {
    Box::pin(async move {
        if context.shell.options().interactive && !context.shell.in_subshell_environment() {
            #[cfg(target_arch = "wasm32")]
            {
                use futures::io::AsyncWriteExt;
                context.stderr().async_io().write_all(b"exit\n").await?;
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                use std::io::Write;
                context.stderr().write_all(b"exit\n")?;
            }
        }
        (*EXIT)(context, args).await
    })
}
