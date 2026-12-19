//! An interactive session: one shell that reads its commands from the session's input, as
//! `bash -i` reads them from a pipe, and keeps its state from one command to the next.
use std::sync::LazyLock;

use brush_core::builtins::{BoxFuture, CommandExecuteFunc};
use brush_core::{
    CommandArg, ExecutionContext, ExecutionControlFlow, ExecutionParameters, ExecutionResult,
    SourceInfo,
};

use super::input::Cancelled;
use super::{
    AgentIdentity, HUNG_UP, LIVE_CAPACITY, Session, SessionInput, SessionOutput, Work, prompt,
    stateless,
};

/// The most text one command may hold. A longer command is refused and none of it runs.
const MAX_COMMAND_BYTES: usize = 1 << 20;

/// What the session writes when it refuses a command longer than [`MAX_COMMAND_BYTES`].
const TOO_LONG: &str = "bash: a command exceeds the 1 MiB input limit of bash-tool\n";

/// The status a refused command leaves, as for any command bash-tool refuses.
const REFUSED: u8 = 2;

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
    ///
    /// A command longer than 1 MiB is refused with status 2. In a here-document's body the reader
    /// drops the body up to its delimiter and reads on, so no line of the refused command runs.
    /// Elsewhere it cannot find where the refused text ends, so the shell exits with status 2.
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
        'commands: loop {
            if let Some(status) = self.write_prompt(false, identity, output).await {
                return status;
            }
            let mut command = String::new();
            let mut document: Option<HereDocumentBody> = None;
            let mut refused = false;
            let mut empty = false;
            let at_end = loop {
                let (line, cut) = match read_whole_line(&input).await {
                    Ok(Some(line)) => line,
                    Ok(None) => break true,
                    // As in bash, the unfinished command is dropped and a new prompt starts.
                    Err(Cancelled) => {
                        self.execute_program(Work::Cancelled, output).await;
                        continue 'commands;
                    }
                };
                let line = String::from_utf8_lossy(&line);
                if let Some(body) = &mut document {
                    if body.ends_with(&line) {
                        // The delimiter counts toward the limit.
                        if !refused && command.len() + line.len() > MAX_COMMAND_BYTES {
                            refused = true;
                            let _ = output.stderr(TOO_LONG.as_bytes().to_vec()).await;
                        }
                        if refused {
                            // A refused body ends with its delimiter as one line, which the
                            // command parsed again finds, however many lines it was read from.
                            command.truncate(body.start);
                            command.push_str(&body.delimiter);
                            command.push('\n');
                        } else {
                            command.push_str(&line);
                        }
                        document = None;
                    } else if !refused {
                        command.push_str(&line);
                        if cut || command.len() > MAX_COMMAND_BYTES {
                            // The body is dropped; the rest of the command is read to its end.
                            refused = true;
                            command.truncate(body.start);
                            let _ = output.stderr(TOO_LONG.as_bytes().to_vec()).await;
                        }
                    }
                } else if cut || command.len() + line.len() > MAX_COMMAND_BYTES {
                    let _ = output.stderr(TOO_LONG.as_bytes().to_vec()).await;
                    self.shell.set_last_exit_status(REFUSED);
                    return self.exit(output).await;
                } else {
                    command.push_str(&line);
                }
                // Within a body only its delimiter changes what the command is.
                if document.is_none() {
                    match self.completeness(&command) {
                        Completeness::Complete => break false,
                        Completeness::Empty => {
                            empty = true;
                            break false;
                        }
                        Completeness::HereDocument(body) => document = Some(body),
                        Completeness::More => {}
                    }
                }
                if let Some(status) = self.write_prompt(true, identity, output).await {
                    return status;
                }
            };
            // Input that a hang-up cut off is lost, as a terminal's is.
            let hung_up = at_end && input.hung_up();
            if refused {
                self.shell.set_last_exit_status(REFUSED);
            } else if !command.is_empty() && !hung_up {
                if self.shell.options().enable_command_history {
                    let _ = self.shell.add_to_history(&command);
                }
                // The limit applies to the entries there, also while recording is off.
                self.trim_history();
                let lines = command.lines().count().max(1);
                // A line with no command runs nothing, so `$?` stays as it was.
                let exit_code = if empty {
                    0
                } else {
                    input.line_started();
                    let exit_code = self.run_with_output(&command, output).await;
                    input.line_ended();
                    exit_code
                };
                self.shell.increment_interactive_line_offset(lines);
                if self.ended {
                    return exit_code;
                }
            }
            if at_end {
                // A hang-up ends bash -i without `exit` on stderr: it runs the EXIT trap and dies
                // of SIGHUP.
                let hung_up = input.hung_up();
                self.exit_notice = !hung_up;
                let status = self.exit(output).await;
                return if hung_up { HUNG_UP } else { status };
            }
        }
    }

    /// Drops the oldest history entries above `HISTSIZE`, as bash keeps the last `HISTSIZE`
    /// commands. An unset or empty `HISTSIZE`, or one that is negative or not a number, keeps
    /// them all.
    fn trim_history(&mut self) {
        let Some(limit) = self
            .shell
            .env_str("HISTSIZE")
            .and_then(|size| size.trim().parse::<i64>().ok())
            .and_then(|size| usize::try_from(size).ok())
        else {
            return;
        };
        let Some(history) = self.shell.history_mut() else {
            return;
        };
        let excess = history.count().saturating_sub(limit);
        if excess == 0 {
            return;
        }
        let kept: Vec<_> = history.iter().skip(excess).cloned().collect();
        let _ = history.clear();
        for item in kept {
            let _ = history.add(item);
        }
    }

    /// Ends the shell with the last command's status: runs its EXIT trap and writes the trap's
    /// output. Returns the status the shell exits with.
    async fn exit(&mut self, output: &mut impl SessionOutput) -> u8 {
        self.ended = true;
        self.run_with_output("", output).await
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
            if std::mem::take(&mut self.exit_notice) {
                // Through the shell's descriptor 2, which `exec 2>&1` may have moved, as in bash.
                use std::io::Write as _;
                let _ = params.stderr(&self.shell).write_all(b"exit\n");
            }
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

    /// Writes the prompt: `PS2` when `continuation`, else `PS1`, or the default prompt that names
    /// the agent when `PS1` is unset. `PS1` and `PS2` expand as a run of the shell, whose output
    /// comes first. Returns the shell's status when that run ended the shell, as a hang-up does;
    /// no prompt is written then.
    async fn write_prompt(
        &mut self,
        continuation: bool,
        identity: &AgentIdentity,
        output: &mut impl SessionOutput,
    ) -> Option<u8> {
        if !continuation && !self.shell.env().is_set("PS1") {
            let home = self.shell.env_str("HOME").map(|home| home.into_owned());
            let prompt = prompt::default_prompt(identity, self.cwd(), home.as_deref());
            let _ = output.stdout(prompt.into_bytes()).await;
            return None;
        }
        let mut prompt = String::new();
        let status = self.expand_prompt(continuation, &mut prompt, output).await;
        if self.ended {
            return Some(status);
        }
        // A prompt has no limit, but one write to the output has.
        for piece in prompt.as_bytes().chunks(LIVE_CAPACITY) {
            if output.stdout(piece.to_vec()).await.is_err() {
                break;
            }
        }
        None
    }

    /// Whether `input` is a whole command, or the session reads another line before it runs it:
    /// for an open quote, construct or here-document, or a trailing line continuation.
    fn completeness(&self, input: &str) -> Completeness {
        // Text nested too deeply to parse safely is complete: validation refuses it.
        if stateless::too_deep_to_parse(input) {
            return Completeness::Complete;
        }
        match self.shell.parse_string(input) {
            Err(brush_parser::ParseError::Tokenizing {
                inner: brush_parser::TokenizerError::UnterminatedHereDocuments(documents),
                ..
            }) => match documents.first() {
                Some(document) => {
                    Completeness::HereDocument(HereDocumentBody::new(input, document))
                }
                None => Completeness::More,
            },
            Err(brush_parser::ParseError::Tokenizing { inner, .. }) if inner.is_incomplete() => {
                Completeness::More
            }
            Err(brush_parser::ParseError::ParsingAtEndOfInput) => Completeness::More,
            Err(_) => Completeness::Complete,
            Ok(_) if self.ends_with_line_continuation(input) => Completeness::More,
            Ok(program) if program.complete_commands.is_empty() => Completeness::Empty,
            Ok(_) => Completeness::Complete,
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

/// What the line reader still needs before it runs a command.
enum Completeness {
    Complete,
    /// A whole input with no command in it, such as a blank or comment-only line.
    Empty,
    More,
    /// The body of a here-document, up to its delimiter.
    HereDocument(HereDocumentBody),
}

/// The body of a here-document that the line reader is in. It compares each line with the
/// delimiter, as the tokenizer does, and parses the command again only once that line comes, so
/// a long body is read in time that grows with its length.
struct HereDocumentBody {
    delimiter: String,
    /// Whether leading tabs go, as with `<<-`.
    strip_tabs: bool,
    /// Whether a backslash-newline joins two lines, as in a document whose tag is not quoted.
    joins_lines: bool,
    /// The length of the command where the body begins.
    start: usize,
    /// The start of a line that a backslash-newline continues. Once it is longer than the
    /// delimiter it is cut to the delimiter's length and ends with a NUL, which no delimiter
    /// holds, so it never matches and no backslash of it joins the next line.
    continued: Option<String>,
}

impl HereDocumentBody {
    fn new(command: &str, document: &brush_parser::UnterminatedHereDocument) -> Self {
        // The tokenizer reports the position after the tag; `<<-` comes before the tag.
        let after_tag = command
            .char_indices()
            .nth(document.position.index)
            .map_or(command.len(), |(index, _)| index);
        let before_tag = &command[..after_tag];
        let operator = before_tag
            .rfind(document.tag.as_str())
            .map_or(before_tag, |tag| &before_tag[..tag]);
        Self {
            delimiter: document.delimiter.clone(),
            strip_tabs: operator.trim_end().ends_with("<<-"),
            joins_lines: document.tag == document.delimiter,
            start: command.len(),
            continued: None,
        }
    }

    /// Whether `line`, with its newline, ends the body.
    fn ends_with(&mut self, line: &str) -> bool {
        let text = line.strip_suffix('\n').unwrap_or(line);
        let mut joined = match self.continued.take() {
            Some(start) => start + text,
            None if self.strip_tabs => text.trim_start_matches('\t').to_owned(),
            None => text.to_owned(),
        };
        let continues = self.joins_lines
            && line.ends_with('\n')
            && joined.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1;
        if continues {
            joined.pop();
            // A line longer than the delimiter never matches it, however it goes on.
            if joined.len() > self.delimiter.len() {
                joined.truncate(joined.floor_char_boundary(self.delimiter.len()));
                joined.push('\0');
            }
            self.continued = Some(joined);
            return false;
        }
        joined == self.delimiter
    }
}

/// The next line of the session's input, with its newline, read in parts when it is longer than
/// the input holds; `None` at the end of the input, and [`Cancelled`] at a cancel at the prompt,
/// which drops what was read of the line. A line longer than [`MAX_COMMAND_BYTES`] is read and
/// dropped, and the flag says so. In its place comes what a here-document's reader needs of it:
/// a NUL, which no delimiter holds, then a backslash if the line ends in an odd run of them, then
/// its newline.
async fn read_whole_line(input: &SessionInput) -> Result<Option<(Vec<u8>, bool)>, Cancelled> {
    let Some(mut line) = input.read_line().await? else {
        return Ok(None);
    };
    // Once the line is cut: whether what was read of it ends in an odd run of backslashes.
    let mut cut = None;
    let mut ends = line.last() == Some(&b'\n');
    while !ends {
        let Some(part) = input.read_line().await? else {
            break;
        };
        ends = part.last() == Some(&b'\n');
        cut = match cut {
            None if line.len() + part.len() <= MAX_COMMAND_BYTES => {
                line.extend(part);
                None
            }
            None => Some(odd_backslashes(odd_backslashes(false, &line), &part)),
            Some(odd) => Some(odd_backslashes(odd, &part)),
        };
    }
    let Some(odd) = cut else {
        return Ok(Some((line, false)));
    };
    let mut stand_in = vec![0];
    if odd {
        stand_in.push(b'\\');
    }
    if ends {
        stand_in.push(b'\n');
    }
    Ok(Some((stand_in, true)))
}

/// Whether text ends in an odd run of backslashes once `part` follows it, given whether it did
/// (`odd`). A newline that ends `part` does not count.
fn odd_backslashes(odd: bool, part: &[u8]) -> bool {
    let text = part.strip_suffix(b"\n").unwrap_or(part);
    let run = text.iter().rev().take_while(|byte| **byte == b'\\').count();
    if run == text.len() {
        odd != (run % 2 == 1)
    } else {
        run % 2 == 1
    }
}

/// `exit` in a session: the shell process itself writes `exit` on stderr as it exits, as an
/// interactive bash does; a subshell, a substitution and a child shell (`bash -c`, which starts
/// with the options of a shell that is not interactive) do not. A failed write still exits, as
/// in bash.
///
/// As in an interactive bash, the shell itself does not exit on a status with more operands
/// after it: the rest of the command line is abandoned with status 2. A first operand that is not
/// a number is reported as such, and the command line goes on.
fn exit(
    context: ExecutionContext<'_>,
    mut args: Vec<CommandArg>,
) -> BoxFuture<'_, Result<ExecutionResult, brush_core::Error>> {
    Box::pin(async move {
        if context.shell.options().interactive && !context.shell.in_subshell_environment() {
            #[cfg(target_arch = "wasm32")]
            {
                use futures::io::AsyncWriteExt;
                let _ = context.stderr().async_io().write_all(b"exit\n").await;
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                use std::io::Write;
                let _ = context.stderr().write_all(b"exit\n");
            }
            // As bash does, `exit` skips one `--` before its status.
            let first = if args.get(1).is_some_and(|arg| arg.to_string() == "--") {
                2
            } else {
                1
            };
            if args.len() > first + 1 {
                let numeric = args[first].to_string().trim().parse::<i64>().is_ok();
                if numeric {
                    return Err(brush_core::Error::from(brush_core::ErrorKind::BuiltinError(
                        Box::new(TooManyArguments),
                        "exit".to_owned(),
                    ))
                    .into_fatal());
                }
                args.truncate(first + 1);
            }
        }
        (*EXIT)(context, args).await
    })
}

/// `exit` with more than one operand in the interactive shell itself: a usage error that
/// abandons the command line.
#[derive(Debug)]
struct TooManyArguments;

impl std::fmt::Display for TooManyArguments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too many arguments")
    }
}

impl std::error::Error for TooManyArguments {}

impl From<&TooManyArguments> for brush_core::ExecutionExitCode {
    fn from(_: &TooManyArguments) -> Self {
        Self::InvalidUsage
    }
}

impl brush_core::BuiltinError for TooManyArguments {}
