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

//! The management commands, keyed by their clap command path.
//!
//! The clap tree defines each command's arguments, and the command output
//! schema defines its JSON output (`crate::model::cli_output::command_output_types`).
//! This table adds what neither of them says: for each mode of the command,
//! its class and its own operation, with the targets of the operation's
//! parts; whether the command stays on the CLI, which of its arguments only
//! the CLI may take, which arguments every other surface must pass, which
//! integer arguments every other surface caps, which arguments read stdin
//! when their value is `-`, and whether it is destructive.
//!
//! A mode's operation is the operation of the shared catalog
//! ([`CatalogOperation`]) that the command exists to perform. The server
//! decides it once: it allows it only when it allows every part of the
//! operation (the card model's D27). The catalog gives the verb and the
//! resource kind of each part; the table adds where the command takes the
//! target of each part from.
//!
//! The table does not record the other requests that the CLI makes around
//! the operation. Each of them is a request of its own, with its own
//! decision, and none of them authorizes the operation. Thus running a
//! command through the CLI can need more than the grants of its operation:
//! the CLI resolves a named agent with `agent : view` reads and a listing
//! that must show the agent, describes a tool with `tool : view` before it
//! starts it, and follows the output of `agent invoke` on a live connection
//! to the agent. A caller who sends the operation's request to the server
//! directly needs only the grants of the operation.
//!
//! This is the classification of 7.5 Rule 6, which the server answers only
//! on the 2.0 card model. Until then the server answers each request with
//! its 1.6 check.
//!
//! Every `golem agent` and `golem invocation` command has a row. The bulk
//! controls outside `golem agent` (`update-agents`, `redeploy-agents`,
//! `component update-agents`, `component redeploy-agents`, and
//! `deploy --reset` or `--redeploy-agents`) have no row on purpose, so that
//! only the CLI offers them.

use CatalogOperation as C;
use CommandClass::*;
use Target::*;
use golem_common::model::authority::{CatalogOperation, TargetKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandClass {
    /// Inspects an execution and needs a read verb on the target. The audit
    /// records it also when it is allowed.
    ManagementRead,
    /// Changes or removes an existing execution. The parts of its operation
    /// name the verbs that authorize it. The audit records it also when it is
    /// allowed.
    ManagementControl,
    /// Creates or upserts an agent, invokes an agent or a tool, or reads,
    /// feeds or cancels an invocation, under invocation grants. The audit
    /// records it only when it is denied.
    InvocationGrant,
    /// Runs a command of a tool hosted by an agent, under the hosted-exec
    /// checks: `agent : exec` on the agent and `tool : invoke` on the tool.
    Exec,
}

/// One way to run a command, chosen by its arguments.
#[derive(Debug, Clone, Copy)]
pub struct Mode {
    /// The mode's name, unique in its row. The integration tests key their
    /// cases by the row's path and this name.
    pub name: &'static str,
    /// The arguments that select the mode; the mode applies when all of them
    /// are given. Empty for the row's default mode. When several modes apply,
    /// the one listed last is the mode.
    pub selected_by: &'static [Selector],
    pub class: CommandClass,
    /// The command's own operation. The server allows it only when it allows
    /// every part of it. The parts whose targets are 5.3 Rule 21 kinds come
    /// first.
    pub operation: CatalogOperation,
    /// Where the command takes the target of each part of the operation
    /// from, in the order of the parts.
    pub targets: &'static [Target],
    /// A condition on the target, from the target and never from the
    /// request, under which the mode needs a catalog operation that the
    /// shared catalog does not have yet. The mode then still makes one
    /// decision, on that operation, and not a second one beside `operation`.
    pub pending_shape: Option<TargetCondition>,
    /// What the never-live mark of the target agent changes.
    pub marked: Marked,
}

/// A condition on one clap argument, by its ID, that selects a mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selector {
    /// The argument is given.
    Given(&'static str),
    /// The argument is given with one of these values among its values.
    Value(&'static str, &'static [&'static str]),
    /// The tool's argument parser (`golem_schema::tool::argv::parse`) answers
    /// the argument's values with the tool's help, not with an invocation.
    /// A help flag after `--`, or as the value of an option, is not help.
    ToolHelp(&'static str),
    /// The saved invocation session at the argument's path holds a start
    /// that the server has not acknowledged: the CLI sends that start again
    /// (`InvocationStart`), not a resume of an accepted invocation.
    SavedStart(&'static str),
    /// The record of the invocation with the argument's ID holds a command of a tool hosted
    /// by an agent: a retry starts that command again (a hosted exec), not a method.
    RecordsHostedTool(&'static str),
}

impl Selector {
    /// The clap argument ID.
    pub const fn arg(&self) -> &'static str {
        match self {
            Selector::Given(arg)
            | Selector::Value(arg, _)
            | Selector::ToolHelp(arg)
            | Selector::SavedStart(arg)
            | Selector::RecordsHostedTool(arg) => arg,
        }
    }
}

/// A condition on the target that the server reads from its definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetCondition {
    /// The tool reads static `File` config fields. 5.3 then needs the
    /// tool-wide `invoke : *` on the tool beside the grant for the start, in
    /// the start's one operation and decision (D27). The catalog has that
    /// part only in the separate operation `read-tool-files`, and has no
    /// start operation that contains it. The tool admission adds a start
    /// operation of a fixed shape with that part, such as
    /// `invoke-tool-with-files`, and selects it for such a tool.
    ToolReadsStaticFileConfig,
}

/// What the never-live mark of the target agent changes in a mode. The
/// server reads the mark from the agent's metadata, never from the request
/// (D12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marked {
    /// The mark changes nothing.
    Same,
    /// On an agent with the mark, the mode's operation is this one instead, on
    /// the same targets. This is a choice of the target, not a second grant
    /// that also allows it.
    Instead(CatalogOperation),
    /// On an agent with the mark, the server refuses the operation whatever
    /// the caller's grants, and changes nothing. D12 permits only automatic
    /// updates and deletion on a marked agent: a manual update stays refused,
    /// under `agent : replay` and under `agent : update-revision` alike.
    /// The executor stores the mark and reports a marked agent as
    /// `Sandboxed`. The server does not refuse a manual update on a marked
    /// agent yet, and only a sandbox fork makes a marked agent, which no
    /// command does outside the executor tests yet.
    Refused,
}

/// Where the command takes the target of a part from. The server fills the
/// target from trusted metadata, never from an owner that the client
/// supplies. The kind of the target decides the shape of a denial (D27): a
/// denied part on an agent or an invocation looks like an unknown ID (5.3
/// Rule 21), and only a part on a tool by name can be a `403`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The agent that the command names: by its key (`Type(parameters)`), or
    /// by its agent ID (`Type[<uuid>]` or a bare UUID), or by the ID of one
    /// of its invocations (`<agent ID>.<UUID>`). The server takes its
    /// environment, type, ID and fingerprint from its metadata (D25, D26).
    /// `agent upsert` names a keyed agent that may not exist yet; the server
    /// then decides on the keyed agent. A part with an invocation verb on the
    /// agent covers the agent's invocations. A command that names two agents,
    /// such as `agent diff`, makes the operation once on each of them.
    Agent,
    /// The agent that the command creates, in its type and environment, with
    /// no fingerprint yet. The admission of a creation and its denial are
    /// not defined yet.
    NewAgent,
    /// The environment that a listing covers. The listing's scope and the
    /// filter of each row decide which rows it shows.
    Environment,
    /// An invocation, with the owner that its record holds: an agent, or a
    /// tool for a standalone tool invocation.
    Invocation(InvocationSelector),
    /// A tool by name. Not a 5.3 Rule 21 kind.
    Tool,
}

impl Target {
    /// The kind of target that the catalog names.
    pub const fn kind(self) -> TargetKind {
        match self {
            Agent | NewAgent => TargetKind::Agent,
            Environment => TargetKind::Environment,
            Invocation(_) => TargetKind::Invocation,
            Tool => TargetKind::Tool,
        }
    }
}

/// Where the command takes the invocation from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationSelector {
    /// The invocation that the command names by its ID: `<agent ID>.<UUID>`,
    /// or `tool:<tool name>.<UUID>` for a standalone tool invocation.
    Id,
    /// The invocations that the command's idempotency key names, on the
    /// agent of `--agent` or on the tool of `--tool`. The server finds them
    /// with a lookup, and the command then addresses each one that it found.
    IdempotencyKey,
    /// The accepted invocation of a saved session (`--resume-session`,
    /// `--takeover-session`).
    Session,
}

#[derive(Debug, Clone, Copy)]
pub struct CommandRow {
    /// The clap command path, such as `&["agent", "list"]`.
    pub path: &'static [&'static str],
    pub modes: &'static [Mode],
    /// The command stays on the CLI: it needs a terminal, live input or live
    /// following, or no JSON output type carries its result (`ssh -c` has no
    /// JSON output type). The row's comment says which.
    pub interactive: bool,
    /// Clap argument IDs that only the CLI may take: they need a terminal,
    /// live input or a local server, write to stdout outside the JSON output,
    /// touch host files, or change agents beyond the command's target.
    pub cli_only_args: &'static [&'static str],
    /// The command's output types that only its CLI-only arguments select, so that no surface
    /// other than the CLI returns them.
    pub cli_only_output_types: &'static [&'static str],
    /// Long flags that every surface other than the CLI always passes.
    pub fixed_args: &'static [&'static str],
    /// Clap argument IDs of integer arguments, with the largest value that every surface other
    /// than the CLI accepts for them.
    pub capped_args: &'static [(&'static str, u64)],
    /// Clap argument IDs whose value `-` reads the process's stdin. A surface
    /// other than the CLI must refuse `-` as their value.
    pub stdin_marker_args: &'static [&'static str],
    /// The command changes or removes state that cannot be restored, or
    /// asks for a confirmation.
    pub destructive: bool,
}

impl CommandRow {
    /// Every mode of the command is a management read.
    pub fn reads_only(&self) -> bool {
        self.modes
            .iter()
            .all(|mode| mode.class == CommandClass::ManagementRead)
    }
}

const fn mode(
    name: &'static str,
    selected_by: &'static [Selector],
    class: CommandClass,
    operation: CatalogOperation,
    targets: &'static [Target],
) -> Mode {
    Mode {
        name,
        selected_by,
        class,
        operation,
        targets,
        pending_shape: None,
        marked: Marked::Same,
    }
}

/// The mode of a row with one mode, which no argument selects.
const fn only(
    name: &'static str,
    class: CommandClass,
    operation: CatalogOperation,
    targets: &'static [Target],
) -> Mode {
    mode(name, &[], class, operation, targets)
}

/// A control of the named agent whose operation the never-live mark
/// changes.
const fn control_of_marked(mode: Mode, marked: Marked) -> Mode {
    Mode { marked, ..mode }
}

/// The start of a tool that reads static `File` config fields needs an
/// operation with one more part, which the catalog does not have yet.
const fn tool_start(mode: Mode) -> Mode {
    Mode {
        pending_shape: Some(TargetCondition::ToolReadsStaticFileConfig),
        ..mode
    }
}

const fn arg(arg: &'static str) -> Selector {
    Selector::Given(arg)
}

const fn arg_is(arg: &'static str, values: &'static [&'static str]) -> Selector {
    Selector::Value(arg, values)
}

const AGENT: &[Target] = &[Agent];
const TOOL: &[Target] = &[Tool];
const AGENT_AND_TOOL: &[Target] = &[Agent, Tool];
const ENVIRONMENT: &[Target] = &[Environment];
const BY_ID: &[Target] = &[Invocation(InvocationSelector::Id)];
const BY_KEY: &[Target] = &[Invocation(InvocationSelector::IdempotencyKey)];
const SESSION: &[Target] = &[Invocation(InvocationSelector::Session)];

pub const COMMAND_TABLE: &[CommandRow] = &[
    // ── golem agent ──────────────────────────────────────────────────────
    // A fresh creation is `agent : create`, not `invoke` (`create-agent`),
    // under the creation admission and the creation card. `--keyed` creates
    // the keyed agent and fails when it exists. The command takes only a key.
    // It is an invocation: an invocation start without a method also decides
    // `create-agent`, so the audit records it only when it is denied.
    CommandRow {
        path: &["agent", "create"],
        modes: &[only("create", InvocationGrant, C::CreateAgent, &[NewAgent])],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // A methodless upsert is `invoke` on any one method of the keyed agent,
    // which it creates when it does not exist (`upsert-agent`). The command
    // takes only a key. It is an invocation, so the audit records it only
    // when it is denied.
    CommandRow {
        path: &["agent", "upsert"],
        modes: &[only("upsert", InvocationGrant, C::UpsertAgent, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // An `arguments` value of `-` binds stdin to a direct stream parameter.
    // The post-deploy flags can update, redeploy or delete every agent of the
    // deployment without a prompt. The upsert, schedule and request admission
    // checks of the invocation stay. `--trigger` schedules the invocation,
    // which is the same operation as a start.
    CommandRow {
        path: &["agent", "invoke"],
        modes: &[
            mode("start", &[], InvocationGrant, C::InvokeAgent, AGENT),
            // A resume or takeover of a saved session reads the session's
            // accepted invocation.
            mode(
                "resume-session",
                &[arg("resume_session")],
                InvocationGrant,
                C::ReadInvocation,
                SESSION,
            ),
            mode(
                "takeover-session",
                &[arg("takeover_session")],
                InvocationGrant,
                C::ReadInvocation,
                SESSION,
            ),
            // A saved session whose start the server has not acknowledged
            // sends that start again: the start can still start work, so it
            // needs `invoke`.
            mode(
                "resume-saved-start",
                &[Selector::SavedStart("resume_session")],
                InvocationGrant,
                C::InvokeAgent,
                AGENT,
            ),
            mode(
                "takeover-saved-start",
                &[Selector::SavedStart("takeover_session")],
                InvocationGrant,
                C::InvokeAgent,
                AGENT,
            ),
        ],
        interactive: false,
        cli_only_args: &[
            "update_agents",
            "redeploy_agents",
            "reset",
            "stdin_format",
            "stdout_format",
            "save_session",
            "resume_session",
            "takeover_session",
            "stream_no_log_level",
            "stream_no_timestamp",
            "logs_only",
        ],
        cli_only_output_types: &[],
        fixed_args: &["--no-stream"],
        capped_args: &[],
        stdin_marker_args: &["arguments"],
        destructive: false,
    },
    CommandRow {
        path: &["agent", "get"],
        modes: &[only("get", ManagementRead, C::ViewAgent, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // Deleting a sandbox fork is `agent : replay` (D12).
    CommandRow {
        path: &["agent", "delete"],
        modes: &[control_of_marked(
            only("delete", ManagementControl, C::DeleteAgent, AGENT),
            Marked::Instead(C::ReplayAgent),
        )],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: true,
    },
    CommandRow {
        path: &["agent", "list"],
        modes: &[only("list", ManagementRead, C::ListAgents, ENVIRONMENT)],
        interactive: false,
        cli_only_args: &["refresh"],
        cli_only_output_types: &[],
        fixed_args: &["--page"],
        capped_args: &[("max_count", 50)],
        stdin_marker_args: &[],
        destructive: false,
    },
    // Live following. `agent : view` reads no invocation output.
    CommandRow {
        path: &["agent", "stream"],
        modes: &[only("follow", InvocationGrant, C::ReadAgentOutput, AGENT)],
        interactive: true,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // Live following, for Bridge SDK-based REPLs. It starts no work. The
    // stdin line is the ID of the REPL's invocation, `<agent ID>.<UUID>`; the
    // CLI opens the live connection to the agent of that ID and selects the
    // invocation's output itself. It reads no agent before.
    CommandRow {
        path: &["agent", "repl-stream"],
        modes: &[only("follow", InvocationGrant, C::ReadAgentOutput, AGENT)],
        interactive: true,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The recorded output from the oplog: the output that the live stream
    // shows, read page by page. It starts no work and reads no agent before.
    CommandRow {
        path: &["agent", "log"],
        modes: &[only("read", InvocationGrant, C::ReadAgentOutput, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &["--page"],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The automatic update of a sandbox fork is `agent : replay` (D12),
    // including a snapshot-assisted one. Its manual update stays refused.
    CommandRow {
        path: &["agent", "update"],
        modes: &[
            control_of_marked(
                mode(
                    "automatic",
                    &[],
                    ManagementControl,
                    C::UpdateAgentRevision,
                    AGENT,
                ),
                Marked::Instead(C::ReplayAgent),
            ),
            control_of_marked(
                mode(
                    "manual",
                    &[arg_is("mode", &["manual"])],
                    ManagementControl,
                    C::UpdateAgentRevision,
                    AGENT,
                ),
                Marked::Refused,
            ),
        ],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: true,
    },
    CommandRow {
        path: &["agent", "resume"],
        modes: &[only("resume", ManagementControl, C::ResumeAgent, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    CommandRow {
        path: &["agent", "simulate-crash"],
        modes: &[only(
            "simulate-crash",
            ManagementControl,
            C::SimulateCrash,
            AGENT,
        )],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: true,
    },
    // `--html` writes a host file; the viewer flags serve or open it locally. An obfuscated export
    // first requests a page at index 1. If the retained start is later, the request expires
    // before `--from` is used. The export's data pages honor `--from`. It cannot use `--page`.
    // A graph export (`--follow-rpc`) reads the whole root and, at each followed call, the callee
    // invocation, which is more than one page, so MCP does not offer it; MCP clients follow calls
    // with `invocation trace`. The catalog's
    // `read-agent-oplog` has no resource, so a page, an entry and a search need the same grant.
    CommandRow {
        path: &["agent", "oplog"],
        modes: &[only("read", ManagementRead, C::ReadAgentOplog, AGENT)],
        interactive: false,
        cli_only_args: &[
            "html",
            "serve",
            "port",
            "open",
            "no_open",
            "obfuscate",
            "keep_scalars",
            "keep_shape",
            "keep_error_text",
            "max_entry_bytes",
            "follow_rpc",
            "max_agents",
        ],
        cli_only_output_types: &[
            "agent.oplog-export-header",
            "agent.oplog-export-agent",
            "agent.oplog-export-link",
            "agent.oplog-export-entry",
            "agent.oplog-export-coverage",
        ],
        fixed_args: &["--page"],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // One page of the oplog query per call. The CLI also reads, by its index,
    // each entry that numbers the calls of an invocation and that is not on
    // the page: the same operation on the same agent.
    CommandRow {
        path: &["agent", "timeline"],
        modes: &[only("read", ManagementRead, C::ReadAgentOplog, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // Each page reads one page of the oplog of each agent, and the entries
    // that complete the calls on it by their index: the operation once on each
    // of the two agents, each with its own decision. A page needs both, so a
    // caller who may read only one of the agents gets no page.
    CommandRow {
        path: &["agent", "diff"],
        modes: &[only("read", ManagementRead, C::ReadAgentOplog, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The server resolves a count of invocations to its cutoff before the
    // decision, and reveals neither on a denial.
    CommandRow {
        path: &["agent", "revert"],
        modes: &[only("revert", ManagementControl, C::RevertAgent, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: true,
    },
    // The reader is the recipient of the filesystem grant. The `stat` that
    // the server makes today to list a path is not a part of the command.
    CommandRow {
        path: &["agent", "files"],
        modes: &[only("list", ManagementRead, C::ListFiles, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The contents are not in the JSON output: the command writes them to a
    // host file, asking before it overwrites one, or as raw bytes to stdout
    // when `--output` is `-`. It stays on the CLI until a command returns them.
    CommandRow {
        path: &["agent", "file-contents"],
        modes: &[only("read", ManagementRead, C::ReadFile, AGENT)],
        interactive: true,
        cli_only_args: &["output"],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    CommandRow {
        path: &["agent", "activate-processor"],
        modes: &[only(
            "activate",
            ManagementControl,
            C::ActivateProcessor,
            AGENT,
        )],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    CommandRow {
        path: &["agent", "deactivate-processor"],
        modes: &[only(
            "deactivate",
            ManagementControl,
            C::DeactivateProcessor,
            AGENT,
        )],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // ── golem invocation ─────────────────────────────────────────────────
    // The command selects the invocation by its ID, or by `--agent` or
    // `--tool` with `--idempotency-key`. A key that several operations used
    // makes `get` read each of them and `cancel` refuse.
    CommandRow {
        path: &["invocation", "get"],
        modes: &[
            mode("by-id", &[], InvocationGrant, C::ReadInvocation, BY_ID),
            mode(
                "by-tool-key",
                &[arg("tool")],
                InvocationGrant,
                C::ReadInvocation,
                BY_KEY,
            ),
            mode(
                "by-agent-key",
                &[arg("agent")],
                InvocationGrant,
                C::ReadInvocation,
                BY_KEY,
            ),
        ],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The listing covers the invocations of the resolved agent. Its scope
    // and the filter of its rows decide which rows it shows.
    CommandRow {
        path: &["invocation", "list"],
        modes: &[only("list", InvocationGrant, C::ListInvocations, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[("page_size", 100)],
        stdin_marker_args: &[],
        destructive: false,
    },
    CommandRow {
        path: &["invocation", "cancel"],
        modes: &[
            mode("by-id", &[], InvocationGrant, C::CancelInvocation, BY_ID),
            mode(
                "by-tool-key",
                &[arg("tool")],
                InvocationGrant,
                C::CancelInvocation,
                BY_KEY,
            ),
            mode(
                "by-agent-key",
                &[arg("agent")],
                InvocationGrant,
                C::CancelInvocation,
                BY_KEY,
            ),
        ],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The operation reads the oplog of the agent that owns the invocation. Each step of the
    // walk below it is a read of its own, in the oplog of one agent of the tree: an agent whose
    // oplog the reader may not read shows as opaque instead of failing the command.
    CommandRow {
        path: &["invocation", "trace"],
        modes: &[only("read", ManagementRead, C::ReadAgentOplog, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[("max_nodes", 100)],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The agent's timeline, narrowed to the invocation: the command reads the
    // oplog of the agent that the invocation ID names, as `agent timeline`
    // does. A standalone tool invocation has no timeline yet.
    CommandRow {
        path: &["invocation", "timeline"],
        modes: &[only("read", ManagementRead, C::ReadAgentOplog, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // The diff of the two agents that the invocation IDs name, narrowed to the
    // two invocations: the operation once on each agent, as `agent diff`.
    CommandRow {
        path: &["invocation", "diff"],
        modes: &[only("read", ManagementRead, C::ReadAgentOplog, AGENT)],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // A retry reads the original's record and invokes its method again, on the agent that owns
    // it. The retry of an ephemeral agent is refused before it sends anything. The CLI reads the
    // recorded request from the agent's oplog, a request of its own that needs `oplog : read`.
    // The check that the idempotency key does not name the original reads the agent's
    // invocations under the key, a request of its own that needs `agent : view`. The check that
    // the method's result contains no stream finds the component of the agent type in the
    // current deployment, a request of its own that needs `environment : view`,
    // `environment : view-deployment` and `environment : view-agent-types`, and reads the
    // agent's metadata (`agent : view`) and the component revision that the agent runs
    // (`component : view`).
    // When the record holds a command of a tool hosted by the agent, the retry starts that
    // command again, a hosted exec; no catalog operation retries a hosted tool, so the read of
    // the original is a request of its own there too. Before the start, the CLI describes the
    // tool for the agent, a request of its own that needs `agent : view` and, on the 2.0 card
    // model, `tool : view`, and pins the start to the deployment revision of the description. The server refuses a tool that provisions
    // files, which needs the pending `invoke-tool-with-files`.
    CommandRow {
        path: &["invocation", "retry"],
        modes: &[
            mode(
                "method",
                &[],
                InvocationGrant,
                C::RetryAgentInvocation,
                &[Invocation(InvocationSelector::Id), Agent],
            ),
            tool_start(mode(
                "hosted-tool",
                &[Selector::RecordsHostedTool("invocation_id")],
                Exec,
                C::HostedExec,
                AGENT_AND_TOOL,
            )),
        ],
        interactive: false,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // ── exec ─────────────────────────────────────────────────────────────
    // Without `-c`, a session; with `-c`, the script's raw stdout and stderr,
    // and no JSON output type. Each command of a session, and a script, is a
    // hosted start of the agent's `bash` tool.
    CommandRow {
        path: &["ssh"],
        modes: &[tool_start(only(
            "session",
            Exec,
            C::HostedExec,
            AGENT_AND_TOOL,
        ))],
        interactive: true,
        cli_only_args: &[],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &[],
        destructive: false,
    },
    // `--stdin` reads a host file, or the process's stdin when its value is
    // `-`; the raw output flags write to stdout or to host files. The help
    // modes apply when the tool's argument parser answers
    // the tool's arguments with its help. A standalone tool invocation is
    // read and cancelled with `golem invocation`.
    CommandRow {
        path: &["tool", "invoke"],
        modes: &[
            // Without `--agent`, a standalone invocation. The server runs it in
            // a fresh owner agent today; the classification is that of a
            // standalone tool invocation.
            tool_start(mode(
                "standalone-start",
                &[],
                InvocationGrant,
                C::InvokeTool,
                TOOL,
            )),
            tool_start(mode(
                "hosted-start",
                &[arg("agent")],
                Exec,
                C::HostedExec,
                AGENT_AND_TOOL,
            )),
            // The tool's help is its description alone.
            mode(
                "standalone-help",
                &[Selector::ToolHelp("tool_args")],
                ManagementRead,
                C::ViewTool,
                TOOL,
            ),
            mode(
                "hosted-help",
                &[arg("agent"), Selector::ToolHelp("tool_args")],
                ManagementRead,
                C::ViewHostedTool,
                AGENT_AND_TOOL,
            ),
        ],
        interactive: false,
        cli_only_args: &["stdin", "stdout", "output", "stderr", "stderr_output"],
        cli_only_output_types: &[],
        fixed_args: &[],
        capped_args: &[],
        stdin_marker_args: &["stdin"],
        destructive: false,
    },
];

#[cfg(test)]
mod test {
    use super::*;
    use crate::command::GolemCliCommand;
    use crate::model::cli_output::{command_output_schema_value, command_output_types};
    use clap::{Command, CommandFactory};
    use std::collections::{BTreeMap, BTreeSet};
    use test_r::test;

    /// Rows outside `golem agent` that the table must keep.
    const REQUIRED_PATHS: &[&[&str]] = &[
        &["invocation", "get"],
        &["invocation", "list"],
        &["invocation", "cancel"],
        &["invocation", "trace"],
        &["invocation", "timeline"],
        &["invocation", "diff"],
        &["invocation", "retry"],
        &["ssh"],
        &["tool", "invoke"],
    ];

    fn find<'a>(root: &'a Command, path: &[&str]) -> Option<&'a Command> {
        path.iter()
            .try_fold(root, |command, name| command.find_subcommand(name))
    }

    fn has_arg(command: &Command, id: &str) -> bool {
        command.get_arguments().any(|a| a.get_id() == id)
    }

    #[test]
    fn every_row_matches_the_clap_tree_and_the_output_schema() {
        let root = GolemCliCommand::command();
        let schema = command_output_schema_value().unwrap();
        let mut problems = Vec::<String>::new();

        let mut rows_per_path = BTreeMap::<String, usize>::new();
        for row in COMMAND_TABLE {
            *rows_per_path.entry(row.path.join(" ")).or_default() += 1;
        }
        for (path, count) in &rows_per_path {
            if *count > 1 {
                problems.push(format!("`{path}` has {count} rows"));
            }
        }

        let agent = find(&root, &["agent"]).expect("golem agent exists");
        let required = agent
            .get_subcommands()
            .map(|subcommand| format!("agent {}", subcommand.get_name()))
            .chain(REQUIRED_PATHS.iter().map(|path| path.join(" ")));
        for path in required {
            if !rows_per_path.contains_key(&path) {
                problems.push(format!("`{path}` has no row"));
            }
        }

        for row in COMMAND_TABLE {
            let path = row.path.join(" ");
            let Some(command) = find(&root, row.path) else {
                problems.push(format!("`{path}` is not a command"));
                continue;
            };
            for arg in row.cli_only_args {
                if !has_arg(command, arg) {
                    problems.push(format!("`{path}` has no argument `{arg}`"));
                }
            }
            let output_types = command_output_types(&path).unwrap();
            for output_type in row.cli_only_output_types {
                if !output_types.iter().any(|known| known == output_type) {
                    problems.push(format!("`{path}` has no output type `{output_type}`"));
                }
            }
            for (arg, _) in row.capped_args {
                if !command.get_arguments().any(|a| a.get_id() == *arg) {
                    problems.push(format!("`{path}` has no capped argument `{arg}`"));
                }
            }
            for arg in row.stdin_marker_args {
                if !has_arg(command, arg) {
                    problems.push(format!("`{path}` has no stdin argument `{arg}`"));
                }
            }
            for flag in row.fixed_args {
                let known = flag.strip_prefix("--").is_some_and(|long| {
                    command.get_arguments().any(|a| {
                        a.get_long() == Some(long)
                            && !row.cli_only_args.contains(&a.get_id().as_str())
                    })
                });
                if !known {
                    problems.push(format!("`{path}` has no allowed flag `{flag}`"));
                }
            }
            check_modes(row, command, &mut problems);
            if row.interactive {
                continue;
            }
            if output_types.is_empty() {
                problems.push(format!(
                    "`{path}` is non-interactive but has no JSON output type"
                ));
            }
            let only_streams = output_types.iter().all(|output_type| {
                schema["definitions"][output_type]["x-golem-output-mode"] == "stream"
            });
            if !output_types.is_empty() && only_streams {
                problems.push(format!(
                    "`{path}` is non-interactive but has only stream output"
                ));
            }
        }

        assert!(
            problems.is_empty(),
            "COMMAND_TABLE does not match the CLI:\n  {}",
            problems.join("\n  ")
        );
    }

    fn check_modes(row: &CommandRow, command: &Command, problems: &mut Vec<String>) {
        let path = row.path.join(" ");
        if row.modes.is_empty() {
            problems.push(format!("`{path}` has no mode"));
        }
        let mut names = BTreeSet::new();
        let mut defaults = 0;
        for mode in row.modes {
            let at = format!("`{path}` mode `{}`", mode.name);
            if !names.insert(mode.name) {
                problems.push(format!("{at} is not the only mode of that name"));
            }
            if mode.selected_by.is_empty() {
                defaults += 1;
            }
            check_selectors(&at, "selects on", mode.selected_by, command, problems);
            check_targets(&at, mode.operation, mode.targets, problems);
            if let Marked::Instead(instead) = mode.marked {
                check_targets(&at, instead, mode.targets, problems);
            }
            if mode.marked != Marked::Same && mode.targets != AGENT {
                problems.push(format!(
                    "{at} depends on the never-live mark outside a control of an agent"
                ));
            }
        }
        if defaults > 1 {
            problems.push(format!("`{path}` has {defaults} default modes"));
        }
    }

    /// The command gives one target to each part of the operation, of a kind
    /// that the part may name. D27: the parts on 5.3 Rule 21 targets come
    /// first, so that a denial of one of them looks unknown before a tool by
    /// name is named in a `403`.
    fn check_targets(
        at: &str,
        operation: CatalogOperation,
        targets: &[Target],
        problems: &mut Vec<String>,
    ) {
        let name = operation.name();
        let parts = operation.parts();
        if parts.len() != targets.len() {
            problems.push(format!(
                "{at} gives `{name}` {} targets for {} parts",
                targets.len(),
                parts.len()
            ));
            return;
        }
        for (index, (part, target)) in parts.iter().zip(targets).enumerate() {
            if !part.targets.contains(&target.kind()) {
                problems.push(format!(
                    "{at} gives part {index} of `{name}` a target that it cannot name: {target:?}"
                ));
            }
        }
        if let Some(first_tool) = targets.iter().position(|target| *target == Tool)
            && targets[first_tool..].iter().any(|target| *target != Tool)
        {
            problems.push(format!(
                "{at} checks a tool by name before a Rule 21 target"
            ));
        }
    }

    fn check_selectors(
        at: &str,
        what: &str,
        selectors: &[Selector],
        command: &Command,
        problems: &mut Vec<String>,
    ) {
        for selector in selectors {
            let Some(arg) = command
                .get_arguments()
                .find(|a| a.get_id() == selector.arg())
            else {
                problems.push(format!("{at} {what} no argument `{}`", selector.arg()));
                continue;
            };
            let Selector::Value(_, values) = selector else {
                continue;
            };
            let possible = arg.get_possible_values();
            for value in *values {
                if !possible.is_empty() && !possible.iter().any(|v| v.matches(value, false)) {
                    problems.push(format!(
                        "{at} {what} `{}` with a value it does not take: `{value}`",
                        selector.arg()
                    ));
                }
            }
        }
    }

    /// `Selector::ToolHelp` is the parser's answer, not a search for a help
    /// flag: `--help` and `-h` are help, and the same token after `--` is a
    /// literal argument of an invocation.
    #[test]
    fn tool_help_is_what_the_argument_parser_answers() {
        let tool: golem_common::schema::tool::Tool =
            serde_json::from_str(include_str!("command_handler/ssh/bash-0.4.0.json")).unwrap();
        let parse = |args: &[&str]| {
            golem_schema::tool::argv::parse(
                &tool,
                &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(),
            )
            .unwrap()
        };
        use golem_schema::tool::argv::ParsedToolArguments::{Help, Invoke};
        assert!(matches!(parse(&["--help"]), Help(_)));
        assert!(matches!(parse(&["-h"]), Help(_)));
        assert!(matches!(parse(&["run", "--help"]), Help(_)));
        assert!(matches!(parse(&["run", "--", "--help"]), Invoke { .. }));
        assert!(matches!(parse(&["run", "--", "-h"]), Invoke { .. }));
    }
}
