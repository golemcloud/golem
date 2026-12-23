# Bash built-in tool

This standalone Golem application builds the `bash` component, which the registry provisions as
the grantable `bash@0.4.0` system tool. It exports two commands. `run` is for finite shell
execution: a call accepts a starting directory and a script, runs the script in a fresh shell,
streams its stdout and stderr to the call's output streams as the script writes them, then returns
the exit code and the directory the script ended in.
`session` is an interactive shell that reads its commands from the call's input stream.

## Enable and invoke

`golem deploy` automatically adds this tool to every deployment as a default tool: it selects the
release, grants it to the environment and binds it to every agent type with
`filesystemAccess: allowed` and no key scope. The tool reads no config key and no secret today: it
works with the agent's files and environment variables.

With this default, everyone who may invoke an agent of the environment can run shell commands on
it. Those commands can read and change the agent's files, and they can read all environment
variables of the agent, also a secret that is kept in one. To turn the default tools off for an
environment:

```yaml
environments:
  production:
    tools:
      defaults: []
```

`tools.defaults` is `"*"` for all default tools, which is also the default, or a list of their
names.

A binding for `bash` under an environment merges with the default and applies to every agent type
of that environment. A key scope in the binding (`[]` for none, or a list of paths for some) limits
config keys and secrets, which this tool does not read today; it does not hide an environment
variable. A binding under one agent type is optional and
can only narrow the environment binding: `golem deploy` warns about a key that it lists and the
environment binding does not allow. For file access `denied` wins:

```yaml
environments:
  production:
    tools:
      bash:
        filesystemAccess: denied
```

A manifest that declares `tools.bash` replaces the default as a whole. The CLI then adds no release
and no binding for `bash`, so the manifest selects the exact release and binds it to each agent, as
for every other registry release:

```yaml
tools:
  bash:
    release:
      account: builtin-tool-owner@golem.cloud
      name: bash
      version: "0.4.0"
agents:
  MyAgent:
    tools:
      bash:
        filesystemAccess: allowed
```

The grant for the default tool is a part of the grant plan of `golem deploy`: the plan shows it,
and a normal deployment makes it after the confirmation (`--yes` gives it). With `--plan` or
`--stage` no grant is made: on an environment that has none yet, `--plan` shows the grant plan and
stops there, and `--stage` is refused, until one normal deployment makes the grant. If the server
does not have the release, the deployment stops and removes no grant.

An agent that exists already gets the tool on its next call after the deployment, as long as its
component revision is part of that deployment. An agent on an older revision gets it when the agent
is updated, for example with `golem deploy --update-agents auto`.

Only `bash` is a default tool. Each sibling tool needs its own declaration, binding and filesystem
grant. After deploying and creating the owner, invoke:

```shell
golem tool invoke --agent 'MyAgent("one")' --stdout --stderr bash -- run 'printf ready; exit 7'
```

`ready` arrives on the call's stdout, and the successful RPC contains `exit_code: 7` and
`cwd: "/"`. `run` declares both output streams as required, so a call that waits for the result
attaches both. A call started with `--trigger` or `--schedule-at` attaches none, and its output is
discarded. To continue where a script left off, pass its returned `cwd` as `--cwd` on the next
call.

An idempotency key belongs to the first call that streams under it. A second call with the same
key is refused with `attempt-conflict` and does not run the script again. To read the recorded
`exit_code` and `cwd` after a lost connection or a crash, use
`golem invocation get --agent 'MyAgent("one")' --tool bash --command run --idempotency-key KEY`.
The output that streamed is not part of the record.

`golem ssh` makes the same calls from a command prompt and carries the returned `cwd` for you. It
shows the output as it arrives; with `-c` it runs one script, passes its stdout and stderr through
and exits with its status:

```shell
golem ssh 'MyAgent("one")'
golem ssh 'MyAgent("one")' -c 'printf ready; exit 7'
```

It remembers nothing but the directory: every command is still a fresh shell. Its prompt completes
command names and paths with Tab by running `compgen -c`, once when a session opens, and a short
listing loop through this tool, so those calls appear among the agent's invocations. When the git
tool is bound to the agent as well, a session with colours also reads `.git/HEAD` to show the
branch, after a command that changed the directory or ran `git`. With piped input it gathers the
lines of an `if`, a loop or a here-document into one command, as bash would read them.
The component does not depend on it.

## Contract

```text
run(cwd: string = "", script: string, timeout: u32 = 600, stdout: stream, stderr: stream)
  -> { exit_code: u8, cwd: string }
```

`script` is positional; `cwd` and `timeout` are options. A script still running `timeout` seconds
after the call started (600 by default, at most 3600; otherwise the declared `invalid-timeout`
error, before anything runs) is stopped as `timeout(1)` stops a command: TERM to the script and
everything it started, so its TERM trap runs, and KILL a second later. The call then writes
`bash: the call exceeded its 600 s time limit` on stderr and returns exit code 124.

A script reads an empty input. The shell acts on control items, which a caller sends apart from
the input: `cancel` (Ctrl+C), `end-of-input` (Ctrl+D on an empty line) and `hang-up`. Golem does
not deliver them to a call yet, so today only the time limit stops a script. A `cancel` sends INT
to the script and everything it started, as Ctrl+C does at a terminal. A script without an INT trap
ends with exit code 130, and the cancel adds no line to stderr. A script with an INT trap runs it
and goes on, so the call returns the script's own status. A cancel never cancels the call itself.
`hang-up` has no effect yet.

Each call creates a fresh shell, as `bash -c`
does, and completes all owned tasks before returning. The script's output reaches the call's
`stdout` and `stderr` streams as the script writes it, byte for byte, but it is not a terminal.
A writer gets ahead of the tool's stream by at most 64 KiB on each stream, then waits. Golem records
each stream as the tool writes it, so a script does not wait for the caller: a caller that reads
late still gets every byte. A caller that closes a stream makes later writes to it fail as writes
to a closed pipe do: the writer gets SIGPIPE (status 141, or a write error under `trap '' PIPE`). The shell reads no startup files (`/etc/profile`, `~/.bashrc`). An agent has
no HOME unless its configuration sets one and no passwd entry, so, as in bash, `~` expands to `/`
and `cd` with no operand fails with `HOME not set`. The shell presents itself as bash on Linux,
whose behaviour it and its commands follow: `OSTYPE` is `linux-musl` and `MACHTYPE` (and
`BASH_VERSINFO[5]`) `wasm32-unknown-linux-musl`, so a script that branches on `$OSTYPE` takes its
Linux path; `HOSTTYPE` is `wasm32`.

Only the working directory crosses calls, and only because the caller passes it. `cwd` must be
an absolute path to an existing directory; otherwise the call returns the declared `invalid-cwd`
error before the shell starts, so no part of the script runs. An empty `cwd` starts where a fresh
shell starts, `/`. Everything else ends with its call: variables, functions, aliases, options,
traps, `$?`, positional parameters, the directory stack and jobs, and each call gets a new `$$`.
Tool access is rediscovered from the current owner on each call.

Anything a later call needs goes in the owner's files, which every call shares. A script that wants
its settings back writes them to a file and a later call sources it:

```shell
declare -p PROJECT >settings.sh; declare -f build >>settings.sh   # one call
. ./settings.sh; build                                              # a later one
```

Nothing is read implicitly: a call sources a file only when its script says so.

Human questions, approval grants, special `sudo` handling and AI commands are absent. Permitted
operations execute directly under Golem's binding, filesystem and middleware rules. Background
jobs (`&`, `wait`, `jobs`, `kill`, `$!`, `$$`) run within one call: jobs still running when the
script ends, wherever they were started and whether disowned or not, are sent HUP, then KILL after
one second, and reported on stderr. See
[docs/process-model.md](docs/process-model.md). `coproc` is refused. Process substitution is
buffered, since there are no processes to run alongside the command: `<(list)` runs to completion
first and the command reads its output as `/dev/fd/63`; `>(list)` keeps what the command writes and
runs on it once the command has finished, so its output follows the command's. After `exec`
(`exec > >(tee log)`), the substitution runs alongside the shell and reads what the shell writes
until the descriptor closes or the script ends. Functions, ordinary
subshells, `$(...)` and `select` are supported.
No tasks, permissions or pending workflows outlast a call.

### Interactive session

```text
session(stdin: stream, stdout: stream, stderr: stream) -> { exit_code: u8 }
```

A `session` call runs one shell, as `bash -i` does, that reads its commands from `stdin`. The shell
keeps its directory, variables, functions, aliases, options, traps and history from one command to
the next. It starts in `/` and reads no startup files. It writes its output to the call's `stdout`
and `stderr` streams, not to a result.

Before the shell reads a command, it writes its prompt to stdout. The prompt is `PS1` when a command
sets it. Otherwise it is the agent's key and the directory, such as `Report("q3"):/data$ `, with
`HOME` shown as `~`. An agent without a key shows its type and the last 8 characters of its ID, such
as `Report[1ab1c5c7]:/$ `. The prompt shows control characters in a key as text and shortens a long
key to 64 characters. A command that is not complete, such as an open quote, loop or here-document,
or a line that ends in a backslash, makes the shell write `PS2` and read the next line.

A command reads the input that follows it on `stdin`: `read name` reads the next line, not the
shell. Commands see no terminal (`test -t 0` is false). Each command's output is written as the
command writes it, as for `run`. History stays in memory: `history` lists it, and the shell writes
no history file.
`set +o history` stops it, and `HISTSIZE`, set to a number of 0 or more, keeps that many of the last
commands from the next line on. `HISTSIZE` is not set at the start, so history keeps every command.
When history drops old commands, `history` numbers the rest from 1, where bash keeps counting. There
is no job control, no `!` history expansion and no line editing. Background jobs that still run when
a command ends are stopped, as at the end of a `run` call.

An error ends its command, not the shell, as in `bash -i`. So does `exit` with operands after its
status, such as `exit 1 2`: it ends the command line with status 2. The shell exits on `exit`, on
`exec` of a command, after a failure under `set -e`, or at the end of `stdin`. On `exit` and at the
end of `stdin` it writes `exit` to stderr, as bash does. It then runs its EXIT trap, and the call
returns the exit status. `bash session` in a script is refused with exit code 2.

If `stdin` fails, the shell ends as `bash -i` does when its terminal hangs up: the command that runs
stops, the input that the shell has not read is lost, the EXIT trap runs, and the call returns 129.
The shell sees the failure only after the data that the caller sent before it. When more than 64 KiB
of that data waits, a command that does not read `stdin` keeps the failure unseen until the command
ends.

Control items (see [Contract](#contract)) act on the whole session, each after the `stdin` bytes
that the caller sent before it. While a line runs, a `cancel` drops the input queued before it
and keeps the input after it, as a terminal flushes its input on Ctrl+C. It sends INT to the
command that runs, and only to it. Unless a `trap` catches or ignores INT, the command stops, the
shell keeps its state, and the prompt returns. A `cancel` runs no RETURN trap of the functions that
it stops. At the `>` prompt, or once the shell has read part of a long line, a `cancel` sends no
signal, drops the input queued before it and the unfinished command, sets `$?` to 130, and shows a
new prompt, as bash does without an INT trap. At the `$` prompt, before the shell has read any of
the next command, a `cancel` changes nothing: the input queued before it runs, and `$?` stays. An
INT trap does not run at a prompt.
While the shell expands a prompt, a `cancel` sends INT to what the expansion runs. Without an INT
trap the expansion stops, and the shell drops the unfinished command, sets `$?` to 130, and shows a
new prompt, as bash does.
`end-of-input` ends the input of the command that runs, once; the next command reads `stdin` as
before. An `end-of-input` that no command of the line reads is dropped when the line ends, also
when the caller sent the next command before it, as in bash with readline: that command reads the
input after it. At the prompt `end-of-input` ends the shell as the end of `stdin` does. An
`end-of-input` after a partial line ends no line; the shell reads on, as bash at a terminal does.
A `cancel` while the EXIT trap runs, after `exit` or after an `end-of-input` at the prompt, stops
the trap, and the shell exits with the status that it exits with, as bash does.

## Implementation

```mermaid
flowchart TD
    C[External tool invocation or agent caller] --> T[component: run]
    T --> S[shell: fresh Brush session in the caller's cwd]
    S --> L[Local commands and bounded cooperative pipes]
    S --> A[component: owner tool discovery and adapter]
    A --> P[golem-schema::tool::argv shared CLI parser]
    P --> R[Guest tool RPC with owner permissions]
    R --> B[Bound sibling tool]
```

- `shell/` and `utilities/` are reusable Rust libraries with no Golem dependency. The shell uses
  Brush's cooperative execution services and runs every command below in-process. HTTP helpers
  expose the supported `curl` and `wget` options, including downloads relative to the shell's cwd.
- `component/` exports the SDK tool, supplies Golem's guest task/timer services before shell
  initialization, checks the starting directory, and adapts discovered owner bindings into
  commands.
- `golem-schema::tool::argv` is also used by the native CLI. Bash passes shell-expanded arguments
  to it; there is no second tool argument grammar. Local commands win name collisions, with a
  diagnostic identifying shadowed tools. Unsupported secret/capability arguments are refused.
- A bound tool is not a child process, so it does not inherit the shell's environment. It gets
  only what its options declare: an option or flag that the command line leaves out and that
  declares an environment variable takes that variable's value, from the shell's exported
  variables. `PWD` is always the directory the shell is in, whatever a script assigned to it, so
  a tool that declares `PWD` on an option starts where the script is. A tool that declares no
  variable gets none of them.
- Every wait in the shell — `sleep`, `timeout`, `read -t`, `tail -s`, the grace period for
  leftover jobs, the call's own time limit and `curl --retry-delay` — goes through Golem's durable
  monotonic clock, and every "now" (`find -mtime`, `date`, `touch`) through its recorded wall
  clock, so a script recovered after a crash sees the same times it saw before. Each wait is one
  durable timer. While a call has nothing to do but wait and one of its timers has `suspend_after`
  (10 s by default) or more to run, Golem may suspend the owner and later resume the call by
  replaying it; the call's own time limit is such a timer in every call.
- HTTP requests go through Golem's durable `wasi:http`. After a crash, Golem is meant to send a
  request that had not finished again: a GET, HEAD, PUT, DELETE, OPTIONS or TRACE with the same
  `Idempotency-Key` header Golem gave it, a POST or PATCH (which Golem does not assume to be
  idempotent) with a new one, so the server may see such a POST or PATCH twice. At this Golem
  version that recovery is unreliable: in testing, fewer than a third of crashes with a request in
  flight recovered, and the rest left the owner hung or permanently failed without sending the
  request again (the [CLI fixture](../../cli/golem-cli/test-data/builtin-bash/README.md)'s test of
  it is quarantined). A script that needs exactly-once should send its own key, which Golem then
  keeps on the resent request:
  `curl -H 'Idempotency-Key: order-42' -d @order.json https://api.example.com/orders`.
- Diagnostics that a caller could miss — a rejected directory, a tool call that failed, a job
  stopped at the end of a run, a refused script — are also written to the agent's log at `warn`
  or `error` (`golem agent oplog` shows them as log entries). stderr is unchanged. Nothing is
  logged per command or per record: each line is an oplog entry.
- Local pipe buffers default to 64 KiB. Full buffers suspend writers and empty buffers suspend
  readers. A synchronous builtin (`declare -p`, `type`, `set`) cannot be suspended, so its output
  goes into the buffer whole, up to 64 MiB. This path has no sequential pipeline fallback. Closing a reader does not cancel a
  sleeping producer or an accepted tool call; an actual failed write follows SIGPIPE disposition.
  A stage runs until it waits or has run a few dozen commands, so a short writer whose output fits
  the pipe finishes before a reader that exits early, as in bash: under `set -o pipefail`,
  `for i in 1 2 3; do echo $i; done | head -n 1` succeeds, while `seq 100000 | head -1` gets SIGPIPE.
- Bound commands collect stdin, then forward their output chunk by chunk while they run. Input
  pumping, output forwarding and terminal waiting run together; independent local stages can
  progress. The stdin attachment is limited to 16 MiB, the host's `max_tool_attachment_bytes`.
  Substitutions are bounded too; see [Limits](#limits).

## Commands

Besides Bash's own builtins, these commands run in-process. There is no process spawning, so
features that need one, or that this platform has no equivalent for, are refused with exit status 2
and a `… is unsupported in bash-tool` diagnostic, never silently skipped: `find -ok`, `xargs -p`,
`umask`, `ulimit`, `enable -n` of a Bash builtin, `enable -f`, `exec -a`/`-c`/`-l`, `bg`, `fg`, `fc`,
`[[ -N ]]`, `cd -@`, `bash -r`/`--restricted`,
`bind -l`/`-p`/`-P`/`-s`/`-S`/`-v`/`-V`/`-q`/`-u`/`-X` (they would need readline's real default
emacs/vi keymap and variable tables to answer faithfully; a *binding* form, such as
`bind '"\C-x": "x"'` or `bind -x`/`-f`/`-r`/`-m`, has nothing to query, so it prints bash's own
`bind: warning: line editing not enabled` and succeeds, matching bash's own non-interactive
behavior exactly),
`help -m`, `suspend -f` (it would stop every process of the call until a `CONT` nothing outside the
call can send), `env -a` for any command but `sh -c` and `bash -c` (whose `$0` it sets; nothing
else here has an argv[0] to give), `source /dev/stdin` (source checks a whole script before it
runs, and a call cannot wait there for a stream still being written), and running a program or script
file (`./build.sh`: `executing files is unsupported in bash-tool`, with bash's status for a file it
cannot execute, 126). A path that names nothing or a directory fails as in bash (`No such file or
directory`, 127; `Is a directory`, 126). Likewise `diff`'s `-d`/`--minimal`, `-n`/`--rcs`,
`-p`/`--show-c-function`, `-I`/`--ignore-matching-lines` and `-F`/`--show-function-line`; `cmp`'s
`-n`/`--bytes`; and `patch`'s `-f`/`--force`, `-F`/`--fuzz` and
`-d`/`--directory` — all real GNU options this build doesn't implement, refused loudly rather than
misread as an unrecognized flag. `diff -y`, `diff -e` and `diff` of non-UTF-8
files run an engine that needs memory for every pair of differing lines, so they refuse inputs with
more than about 4,000 differing lines on each side (`… on files this large is unsupported in
bash-tool`). `numfmt --padding` and `find -printf`'s field widths/precisions turn directly into
that many bytes of padding, so both are capped at 16 MiB (`numfmt: --padding above 16777216 is
unsupported in bash-tool`, exit 2; `find: -printf with a field width/precision this large is
unsupported in bash-tool`, exit 2) instead of attempting an unbounded allocation. `sed`'s compiler
parses nested `{ }` blocks with an explicit stack rather than recursing natively, but still frees a
compiled script's command chain by recursing once per nesting level with no explicit stack — under
WASI that overflows and traps with no way to recover — so it refuses past 5,000 nested `{ }` blocks
in a script (`` sed: SCRIPT:LINE:COL: error: `{' blocks are nested too deeply ``, status 1); GNU sed
has no comparable limit. `jq` parses, compiles and evaluates a program recursively, on the stack the
shell itself uses, so it refuses a program nested more than 256 levels deep — each parenthesised or
bracketed query, object, `if`, `try`, `reduce`/`foreach`, `label`, definition body, function
argument, string interpolation, unary minus, pattern and `?//` alternative is a level — and fewer
when it runs deep inside nested shell calls, before any of it runs (`jq: maximum nesting level
exceeded: deeper nesting is unsupported in bash-tool`, status 2). Flat chains are not nesting: `,`
(a literal array of 10,000 elements), `|`, `as` bindings, arithmetic, `and`/`or`/`//`, path parts,
string parts, object entries and pattern elements run to jq's own limits (jq's `function compiled
to N bytes which is too long`, for about 3,500 `and`s, is not reproduced: such a chain runs).
Evaluation that would recurse past the stack left stops with the same refusal and status, after
the outputs before it: a recursive definition that is not a tail call, from about 90 levels deep
at the top level (tail calls do not recurse), and `walk`, `flatten`, `del`, `paths`-driven updates,
`setpath` and `|=` through values or paths nested a few hundred levels deep; jq runs these. Values
themselves are compared, contained, merged, printed and freed without recursing, however deep: as
jq, printing and `tojson` write anything nested more than 10,000 levels deep as `<skipped: too
deep>`, while jq's errors for comparing, containing and merging values or following paths nested
more than 10,000 levels deep (`Comparison too deep` and its siblings) are not reproduced — those
succeed. `jq`'s JSON reader is capped at 3,000 open arrays, objects and object keys, counted as jq
counts them (`jq: parse error: Exceeds depth limit for parsing at line L, column C`, status 5 —
jq's own message, which jq gives at 10,000).
`jq` does not load modules: an `import` or `include` of a module jq would find on its search
path (`-L`, or `~/.jq`) is refused before the program runs (`jq: module imports are unsupported
in bash-tool`, status 2), and one it would not find is jq's own `module not found` error (status
3); `modulemeta` is refused where it runs
(`jq: modulemeta is unsupported in bash-tool`, status 2); `get_search_list` still reports jq's search
path. `jq`'s regular expressions run on the `regex-bites` engine rather than Oniguruma: a pattern
that does not compile fails with status 5 as in jq, but with that engine's message
(`invalid regex: found open group without closing ')'`, where jq says
`Regex failure: end pattern with unmatched parenthesis`); with the `i` flag it ignores the case
of letters beyond ASCII one letter at a time (`é` matches `É`), where Oniguruma also folds one
letter to several (`ß` matches `SS`). sed's `e` command and `s///e` are refused too, with this canonical wording (exit status 2,
`sed: the 'e' command and substitute flag are unsupported in bash-tool: no shell to run`) — its
own compile-time refusal (before any input line is read), reworded to match every other refusal
here instead of the fork's own status/wording. A refused command
the script names outright refuses the whole script before any of it
runs; one reached another way (through `eval`, a variable) fails where it is reached — exit status 2
for that command — and the script continues. Text the shell runs that the script does not spell
out is checked as `eval`'s is, when it is reached: the command substitutions of `PS4` and `${x@P}`,
and the command `compgen -C` runs. A refused `${x@P}` fails like an expansion error, with status 2,
and a refused `PS4` is traced as written, as bash uses a prompt it cannot expand. `exec cmd` runs `cmd` and then ends the script with its
status, as replacing the shell would; a failed `exec` (the command cannot be found) ends it the same
way. `sh -c` and
`bash -c` run their script through this same shell as an isolated child — `cd`, assignments and
`exit` stay inside it — so `find -exec sh -c …` and `xargs bash -c …` work; script files and
interactive shells are refused, and `sh -c SCRIPT NAME ARGS…` sets `$0` to `NAME` as bash does.
`env [-i] [-u NAME] [-C DIR] [NAME=VALUE]… COMMAND` and `split --filter=COMMAND` run their command
the same way, with the environment `env` describes and, for `split`, each piece on standard input
and its name in `$FILE`.
`bash run …` still invokes the bound bash tool.

`history` keeps a real, working in-memory list — `-s` appends an entry, `-c` clears it, `-d`
deletes one, `-p` expands `!`-event references (`!!`, `!N`, `!-N`, `!string`, `!?string?`) and
prints the result without running it, and `-a`/`-n`/`-r`/`-w` read or write it against a file
(`$HISTFILE` by default). Nothing auto-records into it, though, matching real bash's own
non-interactive behavior: only what a script itself adds with `-s` (or reads in with `-r`/`-n`)
is ever in it.

`eval` and `source`/`.` share the top-level script's all-or-nothing rule: the whole `eval`
argument, or the whole sourced file, is checked for syntax errors before any of it runs, so a
later syntax error means nothing earlier ran either — unlike bash itself, which executes each
command as it is read and so can run earlier commands before reaching a later syntax error.
As in bash, which parses a `$( )`, `<( )` or `>( )` with the command it is in, a syntax error
inside one names the line of the script (or `eval` text, or file) it is on, quotes that whole
line, and exits with 127: in `eval` or a sourced file it ends the shell (a subshell with 1).
Backquotes are parsed only as they run, so a syntax error in one is reported then
(``bash: command substitution: line 2: ...``) and the command goes on. An `eval`'s here-document
left open runs to the end of its text with bash's warning, as a script's does.
`source`/`.` also follows bash's `sourcepath` behavior: a name with no `/` is searched for in
`$PATH` when it is not found relative to the working directory. Sourcing `/dev/stdin`,
`/dev/stdout` or `/dev/stderr` is refused (reading one synchronously, before the pipeline feeding
it can run, would block forever here); a process substitution's `/dev/fd/N` is buffered, not
live, so `source <(cmd)` works.

`find` walks each directory's entries in byte order rather than GNU's own readdir order (POSIX
leaves the order unspecified, and a run recorded in one readdir order that replayed in another
would again risk `Unexpected oplog entry`), so results can list siblings in a different order
than GNU `find` would for the same directory.

An agent's filesystem has no `/dev`, but `/dev/null`, `/dev/stdin`, `/dev/stdout`, `/dev/stderr`
and `/dev/fd/N` work wherever a command takes a file operand, and `test` sees `/dev/null` as a
character device: the shell answers those paths itself (`shell/src/tools/devices.rs`). As on
Linux, `/dev/stdin` on a pipe shares the pipe (`paste /dev/stdin /dev/stdin` takes turns), `/dev/fd/N`
on a regular file opens that file again with its own position, and `/dev/fd/N` for a closed
descriptor does not exist. `/dev/null` keeps nothing, and nothing is written for it. WASI files
have no permission bits or owners, so `test`'s `-r` and `-w` report whether the filesystem lets
the shell read or write the path, `-x` holds only for directories (nothing can be executed), `-O`
and `-G` hold for every existing path (the agent owns its whole filesystem), and `-ef` compares
device and inode. A symbolic
link to an absolute path cannot be created on WASI, so `ln -s /abs/path link` is refused with that
reason; a relative target works. `cp -s` (which creates a symbolic link the same way `ln -s`
does) and `cp -a`/`-d`/`-P` of a source that is already a symbolic link (which recreates its
target text at the new location) get the same check. Nor can a
file whose name holds bytes that are not UTF-8, since WASI
names files with Unicode strings: creating one fails with `Illegal byte sequence`. Shell values
themselves keep such bytes, as bash's do. A script with a syntax error is refused whole, before any of it runs,
with bash's message (``bash: -c: line 2: syntax error near unexpected token `then'``).

| Commands | Source |
|---|---|
| `b2sum base32 base64 basename basenc cksum comm cp csplit date dd dirname du env expand expr factor fmt fold join link ln ls md5sum mkdir mktemp mv nl numfmt od paste readlink realpath rm rmdir sha1sum sha256sum sha512sum shuf sort split touch truncate tsort unexpand unlink uname nproc` | uutils Coreutils fork, run to completion on the command's input |
| `cat cut head printf sleep tail tee tr uniq wc` | Coreutils fork, with drivers that stream one record at a time |
| `sed` | uutils sed fork with a record-at-a-time engine; `-i` and `-s` run on whole files |
| `grep` | GNU grep 3.12 options and BRE/ERE dialect, over `regex` and `fancy-regex` (`-P`, back-references) |
| `jq` | jaq with jq's CLI options and a jq-compatible fork of `jaq-json` |
| `diff` | uutils diffutils formatters, driven by our own CLI (`-r`, `-N`, `-q`, `-y` and more) |
| `patch` | `diffy`'s parser, with our own hunk application: offsets, per-hunk `.rej` files, `-p`, `-R`, `-N`, `--dry-run`, `-o` |
| `cmp find xargs sh bash yes seq rev tac file stat which man hostname install printenv timeout` | This crate |
| `curl wget` | `utilities/wcurl` and `utilities/waget` over `utilities/whttp` |

The commands in this table (and bound tools) also answer to their program paths, as on a
merged-`/usr` Linux system: `/bin/cat f`, `/usr/bin/env x=1 printenv x`, `"$(which jq)" .` and
`xargs /bin/echo` run the command, `[ -x /bin/cat ]` holds, and `which`, `type`, `command -v` and
`hash` report `/bin/cat` as bash reports a program found on `PATH` (`[ -x "$(command -v jq)" ]`
holds). Of Bash's builtins, only those that also ship as programs and cannot change the shell
(`echo printf test [ true false pwd kill`) have program paths, and `type` still calls them
builtins; `/bin/read` or `/bin/cd` is not found, as on Linux. To `builtin`, `enable`, `help`
and `compgen -b` these commands are not shell builtins, as in Bash (`builtin cat`: `not a shell
builtin`, status 1; `help cat`: `no help topics match`), and `compgen -c` lists them as commands. The programs are not files: `/bin`
and `/usr/bin` are not directories (`ls /bin`, `[ -e /bin/cat ]` fail), and any other file there
is refused as a program file is.

**Not included yet: `awk`.** No Rust awk is trustworthy enough to embed today. uutils/awk, the
intended engine, still lacks `for (k in a)`, `getline`, output redirection and range patterns
(its progress issue is uutils/awk#16); the smaller alternatives are single-maintainer projects.
Until it is ready, use `cut`, `sed`, `grep`, `sort` and `jq`; `awk` reports "command not found".

`install` copies files and creates directories -- `SOURCE DEST`, `SOURCE... DIRECTORY`, `-d`, `-D`,
`-t DIR`, `-v`, and `-b`/`-S SUFFIX` for a simple (non-numbered) backup -- but it is a hand-written
tool here, not the uutils fork's own `install`: that one needs uucore's `entries` and `perms`
features (user/group lookup, `chown`) and rustix's `process` feature for `geteuid`/`getegid`, and
none of those build for WASI at all -- the whole features are `#[cfg(unix)]`-gated upstream, not
just the calls inside them, since WASI has no user or group model for them to wrap. Porting that
is a change to shared `uucore` infrastructure every other tool also links against, not a
self-contained one for this crate. `-m`/`-o`/`-g` are accepted and ignored instead, the same
reason `chmod` refuses outright (see below): WASI has no permission bits or owners for them to
change (`ls`/`stat` already answer this sandbox's one fixed mode by file type; see
[Limits](#limits)).

`chmod` always refuses: `chmod: changing file modes is unsupported in bash-tool`, exit 2. `uname`'s kernel-identity fields
are this sandbox's own fixed, documented answers, not `platform_info`'s real (but WASI-runtime,
not Linux-shaped) ones: `-s`/`-o` say `Linux`/`GNU/Linux` and `-m` says `wasm32`, matching
`$OSTYPE=linux-musl` (see [Contract](#contract)); `-n` matches the `hostname` builtin's own answer
(the `GOLEM_AGENT_ID` environment variable, falling back to `localhost`); `-r`/`-v` are a
synthetic modern-kernel-shaped placeholder (`6.1.0`/`#1 SMP`) since no real kernel backs this
sandbox, and `-p`/`-i` report `unknown`, as real `uname` does on a modern Linux system. `nproc`
always reports `1`, this sandbox's one logical core. `dd` runs its progress reporting and its
one-second status-line timer synchronously instead of on a background thread — WASI has no
threads at all here, so `thread::spawn` itself panics rather than returning an error — meaning
`status=progress`'s live ticking during a long copy can't happen (nothing can run concurrently
with the copy loop), though the same final transfer summary still prints once the copy
finishes; `status=none` and every other form (`if`/`of`/`bs`/`count`/`skip`/`seek`/
`conv=notrunc`) behave as GNU's do. `du` has no real inode/device numbers or on-disk block
counts on WASI — there is no stable Rust API for either there, `std::os::wasi::fs::MetadataExt`
is nightly-only (rust-lang/rust#71213) — so it reports every file as its own hard-link group (no
cross-operand or hard-link dedup) and approximates block usage by rounding each file's length up
to a 512-byte block; both mean its numbers can differ noticeably from a real filesystem's, whose
own directory-entry and small-file block accounting is itself filesystem-specific (ext4, tmpfs
and xfs already disagree with each other for the same tree) and not something any portable
implementation could match exactly. `-a`, `-c` and `-h` all work: it is the byte counts
themselves that are approximate, not the shape of the output.

`fmt` has two known residual gaps in its line-fill, both found while fixing the goal-width
rounding bug above, and both left as-is rather than chased further. First, at very narrow widths
(roughly 12-25 columns) GNU sometimes excludes a word that technically still fits the line; the
fork's Knuth-Plass port fits it instead. Second, and more fundamentally: GNU's fill is a genuinely
global optimization over the whole paragraph, so a middle line's chosen break can depend on the
*content of later lines* (appending a sentence at the very end of a paragraph was observed to
change an earlier line's break point, at the same width, with nothing else about that earlier
text changed). Reproducing either exactly would mean diffing against GNU's actual `fmt.c` line by
line — unlike the goal-width fix, which was independently derivable from `fmt --help`'s documented
93% ratio, nothing about these two edge cases is verifiable without that source, which isn't
available to check a port against here. Porting blind, from memory of "roughly what GNU's
algorithm does," risks trading a documented, narrow gap for an undocumented, unverified one.

Some already-embedded commands also stop short of GNU's edge cases rather than refuse them
outright. `rm -rf DIR/` (a trailing slash on a directory operand) fails on this platform's own
`(os error)` wording instead of GNU's, rather than removing the directory as GNU does; `rmdir
DIR/` matches GNU (it removes the directory, trailing slash and all). `ln -sr` (relative symlink)
is refused whenever the source resolves to an absolute path, the same "links to absolute paths
are unsupported in bash-tool" limit every `ln -s` hits on WASI (see above) — `-r` itself parses
fine. `tac -s`/`-b` run as GNU's; `tac -r` (a GNU regex separator) is refused. `xargs` does
split one long argument list across several invocations of the command, the way GNU's own size
limit forces it to. `cp -p`/`-a` of a non-regular source such as `/dev/fd/N` on a pipe streams
its bytes directly rather than going through `fs::copy` (whose generic, non-Linux fast path
requires a regular file); permissions are still preserved separately, same as for a regular
source. `file` recognizes JSON the way libmagic does: a top-level object or array that parses
in full (`serde_json`, already in the dependency tree) reports `JSON text data`; a bare scalar
like `42` or `true`, or valid JSON with trailing garbage after it, does not, matching real
`file`. HTML, XML and CSV are not detected at all (no such check here yet); they fall through
to plain `ASCII`/`Unicode text`, unlike real `file`'s `HTML document, ...`/`XML ... document,
...`/`CSV ...` prefixes. None of these are silently wrong: each either matches GNU for the
common case or fails loudly.

Commands that read input stream it, so `while :; do echo x; done | sed 1q` ends. The commands the
table says run to completion are synchronous code: they get their piped input before they start and
their piped output is forwarded when they finish, so an endless producer or consumer meets the
limits below rather than running forever. Their standard streams are served in memory; a command
whose input or output is a file (`< f`, `> f`) reads or writes it directly. `tac` reads files
backwards, as GNU does, so any size works; `sort` and `jq -s` hold all of their input. Diagnostics match GNU wording where the
[conformance matrix](conformance/README.md) compares them;
deliberate differences have per-case fixtures.

A bound tool that declares stderr has it read alongside its stdout. The shell writes each chunk of
the call's stdout and stderr to the command's fd 1 and fd 2 as it arrives, so pipes, `2>`, `2>&1`
and `2>/dev/null` apply. Under `2>&1` the two channels interleave in the order their chunks arrive. A write that fails, as to a pipe whose reader has gone, cancels the call.
The stderr is the provider's bytes, followed by any diagnostics about the call (`tool error: …`, a
denied or missing tool). The line about a failed
stdout or stderr stream, or a failed write to stdin, starts with the tool and its subcommand, as in
`report export: stdout: resource exhausted`. When the call's error repeats the failure text of the
stream, as after a panic in the tool, the line ends at `failed`, and the text follows once, as the
call's error. The SDK's optional-argument encoding correction is a separate integration gate; tests use
supported sibling argument shapes. See [acceptance evidence](ACCEPTANCE.md).

When a bound command returns the named `golem.tool.ProcessExitStatus` record with exactly one
`exit_code: u8` field, its successful typed result is the shell exit status. The stdout attachment remains the command's output,
even when empty. A nonzero status does not add a diagnostic to stderr; `$?`, `&&` and `||` use
that status, including for commands without stdout. A missing or malformed status fails with status 1 and a result
diagnostic, while preserving the attachment bytes. Other result schemas do not set the exit
status, even if they contain an `exit_code` field. Without declared stdout, ordinary results retain their JSON rendering (strings render as text),
including integer results. This source behavior requires a new published Bash artifact before
it takes effect in provisioned tools.

## Limits

Bash has no fixed limit for these; the tool must, because running out of memory or stack traps
the owning agent. Each limit ends in an error message and a nonzero status, never a trap. One
number, 64 MiB, bounds everything bash-tool holds in memory at once for a single buffer: each
substitution, a finite command's piped input and output, and a synchronous builtin's output into a
pipe. What a call returns is bounded lower, by what Golem can carry (see Output).

- **Memory.** A call holds at most 384 MiB at once: variables and array elements, the text of
  expansions in flight (brace expansion, word expansion, a substitution's output, `mapfile`, `read`,
  here-documents and here-strings), the parse of the script and of `eval`'d and sourced text,
  background jobs, and the buffers above, all counted as the allocator hands them out. An agent's
  memory is capped (1 GiB on the default plan) and running out of it traps the agent, so the rest is
  left for the allocator's free space, the stack, and the copies a command makes between checks;
  scripts that reach the budget peak under 450 MiB of the agent's memory. A script that asks for
  more fails as bash does when `malloc` fails,
  `bash: xmalloc: cannot allocate N bytes: shell memory over 384 MiB is unsupported in bash-tool`
  (status 2), which ends the script, or the subshell, pipeline stage or job it happens in; the call
  returns normally. So `x=a; for i in {1..40}; do x=$x$x; done` ends when `x` reaches 128 MiB,
  appending a 60 MB value to an array ends after a few, and `mapfile` of a 400 MB file ends partway.
  Text whose syntax tree would not fit (a few megabytes of dense commands, in the script itself or
  given to `eval`, `source` or `sh -c`) is refused the same way before any of it runs. A brace
  expansion is sized before any of its words are made: one that would not fit (`{1..100000000}`, or
  more than about 2.3 million numbers) fails as an expansion error does (status 1), with bash's
  own `brace expansion: failed to allocate memory for N elements` and the same suffix; bash leaves
  such a sequence unexpanded instead. A finished job that is never waited for keeps about 28 KB
  until the call ends, so some 13,000 of them fit. A 50 MB variable and its copies, an array of a
  million elements and a brace expansion of a million words fit comfortably.
- **Time.** A call runs for at most its `timeout` argument (600 s by default, at most 3600 s;
  see [Contract](#contract)). The limit reaches a loop of commands that never wait
  (`while :; do x=1; done`), also one that starts a pipeline in each round: each shell and each
  pipeline stage lets the call's timers run after every 64 of its own commands. It cannot
  stop one command that computes for long without waiting (a `sort` of a large file, a regular
  expression that backtracks), which ends first. `timeout DURATION COMMAND` limits one command, as
  GNU's does, with its options, signals and statuses (124 on timeout, 137 on KILL). A `sh -c` or
  `bash -c` runs inside the process the signal ends rather than replacing it, so a TERM trap set
  inside that nested shell does not run; one set by the call's script does. `env
  --block-signal` holds a signal off from its command as `--ignore-signal` does (nothing in a call
  could deliver it once unblocked), so a `trap -p` in that command shows it ignored. A call
  that only waits (a `sleep`, a polling loop, a bound tool that sleeps) can be suspended by Golem
  in the middle of the call (see Implementation). At this Golem version the replay that resumes
  it can hang or permanently fail the owner; that is for Golem to fix.
- **Cancel.** A `cancel` control item sends INT (see [Contract](#contract)). It reaches what the
  time limit reaches, and no more: a loop of commands that never wait is stopped within 64 of its
  commands, also one that starts a pipeline in each round (see Time), and one command that
  computes for long without waiting ends first. A script that ignores INT (`trap '' INT`) runs on
  until its time limit, and one that catches it runs its handler and goes on. A cancel that is
  there before the script starts ends it before any of the script runs. A bound tool's call in the
  cancelled command is cancelled. Background jobs ignore INT, as bash's do without job control, so
  the end of the run stops and reports them like any leftover job.
- **HTTP.** `curl` and `wget` hold at most 64 MiB of a response body when they must buffer it
  (`curl --compressed` decodes the whole body first): past that they fail with
  `curl: response body exceeded 67108864 bytes` (status 4). `curl -m`/`wget -T` bound the whole
  transfer, including a body that keeps arriving: `curl -m 1` on an endless response ends with
  curl's status 28 (`curl: (28) Operation timed out after N milliseconds with M bytes received`).
  The budget is a durable timer raced against the request and each read of its body. WASI-HTTP always
  verifies a server's certificate, so `curl -k`/`--insecure` cannot skip that check: a certificate
  it refuses ends the transfer with curl's status 60 and a message that says `--insecure` is
  unsupported.
- **Nesting.** Function calls, compound commands, `$( )`, `eval`, `source` and `sh -c` share
  Golem's 1 MiB native Wasm stack and a 4 MiB linear-memory stack. The standalone conformance
  runner uses the same native stack budget. Nesting deeper than they can hold ends
  the script as exceeding `FUNCNEST` does in bash, with
  `f: maximum function nesting level exceeded (N): deeper nesting is unsupported in bash-tool`
  (status 1; inside `$( )` only that substitution ends). A function that recurses through one
  `if` reaches about 75 levels, a bare `f() { f; }` 150. `FUNCNEST` itself works as in bash.
  Arithmetic variable references nest at most 200 deep (bash: 1024), with bash's
  `expression recursion level exceeded` error. An arithmetic expression may nest 50 levels of
  parentheses, prefix operators (`-`, `!`, `++`) and right-associative operators (`**`, `=`, `?`)
  (bash: over 10,000), which x86-64's larger frames hold at the shell's deepest nesting; deeper
  fails as an arithmetic error, `arithmetic expression nesting level
  exceeded (N): deeper nesting is unsupported in bash-tool` (status 1). A chain of other operators
  does not nest: `$(( $(paste -sd+ sizes) ))` over 100,000 numbers works. A prompt string that
  expands itself (`x='${x@P}'`) ends the shell with the nesting error (bash overflows its stack).
  A script nested more than 64 levels deep in its text (compound commands, substitutions and
  `${ }` expansions, here-document bodies included) is refused before it runs (`shell code is
  nested too deeply for bash-tool`). Text built at run time and nested more than 128 levels deep
  (a subscript from a variable's value, text given to brace expansion) fails with `maximum
  nesting level exceeded: deeper nesting is unsupported in bash-tool` (status 1). `find`'s
  expression parser nests once per real `(` or `!`/`-not`, so an expression with more than 1,000
  of those nested (not a flat `-a`/`-o`/`,` chain, which parses as a loop) is refused the same way
  (`find: maximum nesting level exceeded: deeper nesting is unsupported in bash-tool`, status 2).
  `test` and `[` read `-a` and `-o` lists and runs of `!` of any length, but parentheses nested at
  most 64 deep (bash: no fixed limit); deeper fails with `test: maximum nesting level exceeded:
  deeper nesting is unsupported in bash-tool` (status 2). `[[ ]]` reads a run of `!` of any
  length. An extended glob built at run time nests at most 24 levels, and nested `!( )` stop after
  about a dozen, as each repeats its body; deeper fails with the same error (status 1, ending that
  command line) wherever it is matched (`[[ ]]`, `case`, `${x#…}`, pathname expansion), where bash
  matches it. `globstar` walks a tree of any depth.
- **Embedded utilities.** A command that runs to completion (see Commands) gets at most 64 MiB of
  piped input and keeps at most 64 MiB of each output stream bound for a pipe. Past the output
  limit its writes fail as to a closed pipe. A reader that stops early (`yes | nl | head -1`,
  `shuf -r … | head -3`) sees bash's answer; if the cut is read, the command fails with
  `nl: standard input over 64 MiB is unsupported in bash-tool` or `…: output over 64 MiB …`
  (status 1). Files have no such limit: `base64 big > out` works at any size.
- **sort** holds its input in memory (WASI has no threads for GNU's external merge) and refuses
  more than 64 MiB or 2 million lines: `sort: input over 64 MiB or 2000000 lines is unsupported in
  bash-tool`, status 2.
- **Substitutions.** `$( )`, `<( )` and `>( )` hold at most 64 MiB each in memory. Past it their
  writers get SIGPIPE. A command substitution then fails and ends the script, as an expansion
  error does (`command substitution: output over 64 MiB is unsupported in bash-tool`, status 1); a
  command that reads a process substitution up to the cut gets a read error there
  (`cat: /dev/fd/63: process substitution output over 64 MiB is unsupported in bash-tool`), so
  `cat <(yes) | head -1` still prints `y` as in bash.

## Build and verify

Build it from the repository root:

```shell
cargo make build-bash-tool
```

It runs `golem.yaml`'s release preset with golem-cli: a Cargo build with the latest stable Rust
toolchain and the profile `Cargo.toml` pins. The component is named
`golem:bash`, and the `copy` command writes it to `builtin-tools/bash.wasm`. That file is not
committed: built-in artifacts are published as immutable releases of `golemcloud/golem-builtins`
as part of tagged Golem releases and pinned by SHA-256 in the generated
`builtin-artifacts.release.json`. Development uses `cargo make ensure-builtin-artifacts` to
rebuild changed inputs locally. The Golem SDK is a path dependency: changes to it or to this
workspace require a local rebuild, not a publication or lock update. See
[the release procedure](../../BUILTIN_ARTIFACTS.md) for publication.

A published artifact is immutable: any change to the component's bytes needs a new artifact
version, and a change to the exported tool metadata a new tool version
(`#[tool_definition(version = …)]`) and a matching `release_version` in the registry's descriptor
as well.

The independent workspace commits its own `Cargo.lock`. Forks are pinned by git revision in the
workspace `[patch.crates-io]`; no local dependency overrides are required. Each pinned revision of
a `golemcloud` fork carries a release tag in that fork (`golem-v1`, `golem-v2`, …). A tag with a
point, such as `golem-v4.1`, names a revision that builds on the tag before the point. The tag names
the revision, and the revision stays the pin.

| Dependency | Repository | Tag | Revision |
|---|---|---|---|
| Brush | `golemcloud/brush` | `golem-v4.4` | `4339c926dc5874467789b4438966ba69edba6c80` |
| Coreutils | `golemcloud/coreutils` | `golem-v2` | `a90e83807f50171501d5d8f7da29469543b42e83` |
| sed | `golemcloud/sed` | `golem-v1` | `794cb2bc9b00ba17432fda74f1bc74d0965e46dc` |
| jaq-json, jaq-core, jaq-std | `golemcloud/jaq` | `golem-v1` | `c26f142e19128acda39f0c6668b38a581193b388` |
| diffutils (upstream, past the wasip2 build fix) | `uutils/diffutils` | none | `3f7a9a6ff3ee584d1cedbe013ebdebb437ad33b8` |

Golem SDK and schema paths are repository-relative. Source attribution is retained in `NOTICE`
and `LICENSE`.

```shell
cargo test --manifest-path builtin-tools/bash/Cargo.toml --locked --workspace --lib
cargo test --manifest-path builtin-tools/bash/Cargo.toml --locked -p bash-shell --test execution
cargo clippy --manifest-path builtin-tools/bash/Cargo.toml --locked --workspace --all-targets --all-features --target wasm32-wasip2 -- -D warnings
CARGO_TARGET_WASM32_WASIP2_RUNNER="wasmtime run -Sp3 -Shttp -Wcomponent-model-async=y --dir /tmp::/tmp" \
  cargo test --manifest-path builtin-tools/bash/Cargo.toml --locked --target wasm32-wasip2 -p bash-shell -p whttp --lib
cargo make test-builtin-bash-pipelines
cargo make build-golem
cargo make build-golem-cli
cargo test -p golem-cli --test integration -- app::builtin_bash --report-time
```

The [CLI fixture](../../cli/golem-cli/test-data/builtin-bash/README.md) documents the HTTP and
recovery tests, and the [conformance matrix](conformance/README.md) the standalone Bash-oracle
tests. The matrix runs the shell under WASI CLI and Wasmtime, whereas the fixture invokes the
provisioned component through a real Golem server. The fixture's tests use the
`builtin-tools/bash.wasm` in the checkout, with no checksum check, so after a change to this
workspace, rebuild it (`cargo make build-bash-tool`) before you run them.
