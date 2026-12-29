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

//! Management grants (7.5 Rules 5 and 6), over the CLI's command table.
//!
//! `CASES` writes out, for every mode of every `COMMAND_TABLE` row, the
//! mode's own operation, by hand and not from the table, with the grants
//! that allow it and the look of its denial. The coverage test compares
//! `CASES` with the table, and the grants of each case with the parts of its
//! operation.
//!
//! A case covers the mode's operation only. The tests that check it make the
//! operation's request as the caller directly through the service clients,
//! not through the CLI: the CLI makes other requests around the operation,
//! each of which needs grants of its own.
//!
//! Each case also names what the agent's oplog keeps of the caller who asks
//! for the mode: the entry of the effect that holds the caller as its
//! requester, or no record and why. A mode that
//! controls an agent or cancels an invocation must name one; every other
//! mode records nothing.
//!
//! The server answers these grants only on the 2.0 card model: the 2.0
//! authorizer behind every check, and 2.0 permission shares that install the
//! grants of a case. The tests that make each request as the caller and
//! compare its outcome with `CASES` need both. Cases that also need more:
//!
//! | Case | Needs |
//! | --- | --- |
//! | Interrupting or resuming a standalone tool invocation, or reading its oplog, without the grant looks like an unknown invocation | REST and CLI entry points for standalone tool invocations and their controls, and command rows for those controls |
//! | `invocation list` returns only the invocations that the caller's `invocation : read` covers, with success | The scope and the filter of `list-invocations` |
//! | Closing a tool-owned webhook without `close-webhook` looks like an unknown webhook | Commands that list and close webhooks, and their rows |
//! | A caller resumes or takes over its own saved session with `invocation : read`, and without it gets the ordinary denial | A seed whose session the caller starts after its grants are installed |
//! | `agent : replay` on a type updates a sandbox fork of that type automatically and deletes it; a manual update of the fork is refused under any grant; and the grant neither updates nor deletes an agent of that type without the never-live mark | The refusal of new work and of a manual update on a marked agent; a command that makes a sandbox fork |
//! | The start of a tool that reads static `File` config fields needs the tool-wide `invoke : *` beside the grant for the start, in its one decision | A start operation of a fixed shape with that part, such as `invoke-tool-with-files`, which the tool admission selects for such a tool |
//! | With `agent : view` and `oplog : read` only, every control, fresh creation, agent or tool invocation and hosted exec of the table is denied and changes nothing, also when sent to REST directly | The management grants enforced on the 2.0 card model |
//! | With `invocation : read` but no `cancel`, a cancel of a running invocation looks like an unknown invocation and leaves it uncancelled; with `cancel` it is cancelled; an exact `cancel` grant does not cover another invocation of the same agent | The management grants enforced on the 2.0 card model |
//! | A caller who keeps `invocation : send` on a tool invocation, but lost `agent : exec` or the tool's `invoke` after the start, can no longer send input to it, and the invocation receives nothing | The tool admission on input; a fixture that binds the built-in `bash` tool to an agent |
//! | The retry of a hosted tool invocation by a caller who has the grants of the hosted exec but not `tool : view` is refused when it describes the tool, and starts nothing; with `tool : view` the same caller retries | The `tool : view` part of `view-hosted-tool` enforced on the 2.0 card model |

use golem_cli::command_table::{COMMAND_TABLE, CommandClass, Marked, Mode, Selector, Target};
use golem_common::model::authority::{CatalogOperation, ResourceKind};
use golem_service_base::model::auth::audit::audited_when_allowed;
use std::collections::BTreeSet;
use test_r::test;

// ── The expected classification ─────────────────────────────────────────

/// What a grant of a case is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum On {
    /// The target agent.
    Target,
    /// Every agent of the target's type.
    TargetType,
    /// Every invocation of the addressed owner: the target agent, or the
    /// tool for a standalone tool invocation addressed by `--tool`.
    TargetInvocations,
    /// The tool that the exec and tool modes address.
    Tool,
}

/// One grant that a case gives the caller: the class and verb of the 2.0
/// class catalog, its owner and its resource, in grant text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Grant {
    class: &'static str,
    verb: &'static str,
    on: On,
    resource: &'static str,
}

const fn grant(class: &'static str, verb: &'static str, on: On, resource: &'static str) -> Grant {
    Grant {
        class,
        verb,
        on,
        resource,
    }
}

/// How a request denied for a missing grant must look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LooksLike {
    /// The same response as the caller's own request on an agent that does
    /// not exist. Only for a request whose owner, with full authority, does
    /// not get the unknown-agent `404`; each use says why.
    UnknownAgent,
    /// The `404` that the owner gets for an agent of the same type that does
    /// not exist. The caller's own request on a missing agent is not the
    /// baseline: a server that refuses every such request alike with a `403`
    /// would pass that comparison. The two responses differ only in the
    /// requested agent ID.
    MissingAgent,
    /// The `404` with `INVOCATION_NOT_FOUND` that the owner gets for an
    /// invocation of the same agent that does not exist, by its ID or by its
    /// idempotency key. The two responses differ only in the requested agent,
    /// invocation ID and key.
    MissingInvocation,
    /// A `403`, for a part on a tool by name.
    Forbidden,
    /// Not decided yet, with what decides it. The case asserts no shape.
    Pending(&'static str),
}

/// A mode of a command row as the plan classifies it: its own operation,
/// with the grants that allow it and the look of each one's denial.
struct Case {
    path: &'static [&'static str],
    mode: &'static str,
    /// The arguments that select the mode, spelled `arg` or
    /// `arg=value|value` and joined by `, `; `default` for none.
    selected_by: &'static str,
    class: CommandClass,
    /// The mode's operation, spelled `operation @target …` with one target
    /// for each part of the operation. Then
    /// ` | if condition: pending catalog operation` when a condition on the
    /// target needs an operation that the catalog does not have yet, and
    /// ` | marked: operation` or ` | marked: refused` for what the never-live
    /// mark changes.
    operation: &'static str,
    /// One grant for each part of the operation, in the order of the parts.
    grants: &'static [(Grant, LooksLike)],
    record: Record,
}

/// What the agent's oplog keeps of the caller who asks for a mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    /// The entry of this type that records the effect of the mode holds the
    /// caller as its requester. A resume writes `Resumed` when it continues an
    /// interrupted invocation, and `ResumeRequested` otherwise.
    Requester(&'static str),
    /// No entry names the caller, for this reason.
    None(&'static str),
}

/// The record of a mode that neither controls an agent nor cancels an
/// invocation.
const NOT_A_CONTROL: Record = Record::None("not a control");
/// The reasons for which a control records no caller: a deletion removes the
/// oplog with the agent.
const NO_RECORD_REASONS: &[&str] = &["the oplog goes with the agent"];

const VIEW: Grant = grant("agent", "view", On::Target, "");
/// A read of the agent's metadata, which the owner gets as a `404` for a
/// missing agent.
const VIEW_DENIED: (Grant, LooksLike) = (VIEW, LooksLike::MissingAgent);
/// A read of the agent's oplog, which the owner gets as a `404` for a missing
/// agent, also when the agent is deleted after the metadata check.
const OPLOG_READ: (Grant, LooksLike) = (
    grant("oplog", "read", On::Target, ""),
    LooksLike::MissingAgent,
);
const TOOL_VIEW: (Grant, LooksLike) = (grant("tool", "view", On::Tool, ""), LooksLike::Forbidden);
const TOOL_INVOKE_RUN: (Grant, LooksLike) = (
    grant("tool", "invoke", On::Tool, "run"),
    LooksLike::Forbidden,
);
/// A read of an invocation by its ID or by its idempotency key, or of its
/// result.
const INVOCATION_READ: (Grant, LooksLike) = (
    grant("invocation", "read", On::TargetInvocations, ""),
    LooksLike::MissingInvocation,
);
const INVOCATION_CANCEL: (Grant, LooksLike) = (
    grant("invocation", "cancel", On::TargetInvocations, ""),
    LooksLike::MissingInvocation,
);
/// The output of an agent's invocations on the live connection of
/// `agent stream` and `agent repl-stream`, which names no invocation. Without `invocation : read` the server
/// refuses the connection; it does not open it and hold back output. The
/// connection addresses the agent by its ID, so the refusal is the response
/// for an agent that does not exist.
const CONNECTION_OUTPUT: (Grant, LooksLike) = (
    grant("invocation", "read", On::TargetInvocations, ""),
    LooksLike::MissingAgent,
);
/// The recorded output of `agent log`, which the oplog holds and which names no
/// invocation: the output of every invocation of the agent, as the live
/// connection carries it. Without `invocation : read` the server refuses the
/// read. The read addresses the agent by its ID, so the refusal is the
/// response for an agent that does not exist.
const RECORDED_OUTPUT: (Grant, LooksLike) = (
    grant("invocation", "read", On::TargetInvocations, ""),
    LooksLike::MissingAgent,
);
/// A saved session names its invocation by a server-signed token. The token
/// is bound to the account and the principal that started the session: the
/// server refuses it for anyone else with `Unauthorized` before any
/// decision. Only the starter reaches the decision, and the starter already
/// knows that the invocation exists, so a denial hides nothing and needs no
/// unknown-invocation baseline. With the grant, the resume or takeover
/// works; without it, the caller gets the ordinary denial.
///
/// A session that the owner starts cannot serve these cases: the caller's
/// resume cannot reach the decision even with every grant. The session cases
/// need a seed whose session the caller starts after its grants are
/// installed.
const SESSION_READ: (Grant, LooksLike) = (
    grant("invocation", "read", On::TargetInvocations, ""),
    LooksLike::Pending(
        "GOL-2246, after GOL-1297: a seed whose session the caller starts after its grants are installed",
    ),
);

/// A control of the agent, which the owner gets as a `404` for a missing
/// agent.
const fn control(verb: &'static str, resource: &'static str) -> (Grant, LooksLike) {
    (
        grant("agent", verb, On::Target, resource),
        LooksLike::MissingAgent,
    )
}

/// The owner's start creates the missing agent.
const INVOKE_ADD: (Grant, LooksLike) = (
    grant("agent", "invoke", On::Target, "add"),
    LooksLike::UnknownAgent,
);
/// The invoke of the method that the original's record holds, on the agent that owns it.
const RETRY_INVOKE: (Grant, LooksLike) = (
    grant("agent", "invoke", On::Target, "fail_once"),
    LooksLike::MissingAgent,
);
/// The owner's simulated crash of a missing agent succeeds and changes
/// nothing. It moves to `MissingAgent` when the server answers it with the
/// `404`.
const SIMULATE_CRASH: (Grant, LooksLike) = (
    grant("agent", "simulate-crash", On::Target, ""),
    LooksLike::UnknownAgent,
);

/// The description of a tool bound to the agent.
const VIEW_HOSTED_TOOL: &[(Grant, LooksLike)] = &[VIEW_DENIED, TOOL_VIEW];
const EXEC: &[(Grant, LooksLike)] = &[control("exec", ""), TOOL_INVOKE_RUN];
/// The start of an `ssh` command through an invocation session. The owner's
/// start on a missing agent is rejected as `InternalError` today: the session
/// maps only a top-level `AgentNotFound` to `NotFound`, not the one that the
/// metadata read wraps. The denial has no baseline until the session answers
/// that start with `NotFound`.
const SESSION_EXEC: &[(Grant, LooksLike)] = &[
    (
        grant("agent", "exec", On::Target, ""),
        LooksLike::Pending(
            "GOL-2246: the session answers the owner's tool start on a missing agent with `NotFound`",
        ),
    ),
    TOOL_INVOKE_RUN,
];
const HOSTED_START: &str =
    "hosted-exec @agent @tool | if tool-reads-static-file-config: pending catalog operation";

const fn case(
    path: &'static [&'static str],
    mode: &'static str,
    class: CommandClass,
    operation: &'static str,
    grants: &'static [(Grant, LooksLike)],
) -> Case {
    Case {
        path,
        mode,
        selected_by: "default",
        class,
        operation,
        grants,
        record: NOT_A_CONTROL,
    }
}

const fn selected(selected_by: &'static str, case: Case) -> Case {
    Case {
        selected_by,
        ..case
    }
}

const fn recorded(record: Record, case: Case) -> Case {
    Case { record, ..case }
}

use CommandClass::{Exec as ExecClass, InvocationGrant, ManagementControl, ManagementRead};

const CASES: &[Case] = &[
    case(
        &["agent", "create"],
        "create",
        InvocationGrant,
        "create-agent @new-agent",
        &[(
            grant("agent", "create", On::TargetType, ""),
            LooksLike::Pending("GOL-1296: the admission of a creation and its denial"),
        )],
    ),
    // Any one method allows the upsert; `add` is the one that the case
    // grants. The owner's upsert of a missing keyed agent creates it.
    case(
        &["agent", "upsert"],
        "upsert",
        InvocationGrant,
        "upsert-agent @agent",
        &[(
            grant("agent", "invoke", On::Target, "add"),
            LooksLike::UnknownAgent,
        )],
    ),
    case(
        &["agent", "invoke"],
        "start",
        InvocationGrant,
        "invoke-agent @agent",
        &[INVOKE_ADD],
    ),
    selected(
        "resume_session",
        case(
            &["agent", "invoke"],
            "resume-session",
            InvocationGrant,
            "read-invocation @invocation:session",
            &[SESSION_READ],
        ),
    ),
    selected(
        "takeover_session",
        case(
            &["agent", "invoke"],
            "takeover-session",
            InvocationGrant,
            "read-invocation @invocation:session",
            &[SESSION_READ],
        ),
    ),
    selected(
        "resume_session=saved-start",
        case(
            &["agent", "invoke"],
            "resume-saved-start",
            InvocationGrant,
            "invoke-agent @agent",
            &[INVOKE_ADD],
        ),
    ),
    selected(
        "takeover_session=saved-start",
        case(
            &["agent", "invoke"],
            "takeover-saved-start",
            InvocationGrant,
            "invoke-agent @agent",
            &[INVOKE_ADD],
        ),
    ),
    case(
        &["agent", "get"],
        "get",
        ManagementRead,
        "view-agent @agent",
        &[VIEW_DENIED],
    ),
    recorded(
        Record::None("the oplog goes with the agent"),
        case(
            &["agent", "delete"],
            "delete",
            ManagementControl,
            "delete-agent @agent | marked: replay-agent",
            &[control("delete", "")],
        ),
    ),
    // The case without the grant is a visibility test that needs the scope
    // and the filter of `agent list`: a listing filters, it does not refuse.
    case(
        &["agent", "list"],
        "list",
        ManagementRead,
        "list-agents @environment",
        &[(
            grant("agent", "view", On::TargetType, ""),
            LooksLike::Pending("GOL-1404: a listing returns only the agents that `view` covers"),
        )],
    ),
    case(
        &["agent", "stream"],
        "follow",
        InvocationGrant,
        "read-agent-output @agent",
        &[CONNECTION_OUTPUT],
    ),
    case(
        &["agent", "repl-stream"],
        "follow",
        InvocationGrant,
        "read-agent-output @agent",
        &[CONNECTION_OUTPUT],
    ),
    case(
        &["agent", "log"],
        "read",
        InvocationGrant,
        "read-agent-output @agent",
        &[RECORDED_OUTPUT],
    ),
    recorded(
        Record::Requester("PendingUpdate"),
        case(
            &["agent", "update"],
            "automatic",
            ManagementControl,
            "update-agent-revision @agent | marked: replay-agent",
            &[control("update-revision", "")],
        ),
    ),
    // On a never-live fork the server refuses a manual update under any
    // grant (D12). The replay case of the module docs waits for the refusal.
    recorded(
        Record::Requester("PendingAgentInvocation"),
        selected(
            "mode=manual",
            case(
                &["agent", "update"],
                "manual",
                ManagementControl,
                "update-agent-revision @agent | marked: refused",
                &[control("update-revision", "")],
            ),
        ),
    ),
    recorded(
        Record::Requester("Resumed or ResumeRequested"),
        case(
            &["agent", "resume"],
            "resume",
            ManagementControl,
            "resume-agent @agent",
            &[control("resume", "")],
        ),
    ),
    recorded(
        Record::Requester("SimulatedCrash"),
        case(
            &["agent", "simulate-crash"],
            "simulate-crash",
            ManagementControl,
            "simulate-crash @agent",
            &[SIMULATE_CRASH],
        ),
    ),
    case(
        &["agent", "oplog"],
        "read",
        ManagementRead,
        "read-agent-oplog @agent",
        &[OPLOG_READ],
    ),
    case(
        &["agent", "timeline"],
        "read",
        ManagementRead,
        "read-agent-oplog @agent",
        &[OPLOG_READ],
    ),
    // The operation once on each of the two agents; a caller who may read
    // only one of them gets no page.
    case(
        &["agent", "diff"],
        "read",
        ManagementRead,
        "read-agent-oplog @agent",
        &[OPLOG_READ],
    ),
    recorded(
        Record::Requester("Revert"),
        case(
            &["agent", "revert"],
            "revert",
            ManagementControl,
            "revert-agent @agent",
            &[control("revert", "")],
        ),
    ),
    case(
        &["agent", "files"],
        "list",
        ManagementRead,
        "list-files @agent",
        &[(
            grant("filesystem", "list", On::Target, "/**"),
            LooksLike::MissingAgent,
        )],
    ),
    case(
        &["agent", "file-contents"],
        "read",
        ManagementRead,
        "read-file @agent",
        &[(
            grant("filesystem", "read", On::Target, "/**"),
            LooksLike::MissingAgent,
        )],
    ),
    recorded(
        Record::Requester("ActivatePlugin"),
        case(
            &["agent", "activate-processor"],
            "activate",
            ManagementControl,
            "activate-processor @agent",
            &[control("activate-processor", "")],
        ),
    ),
    recorded(
        Record::Requester("DeactivatePlugin"),
        case(
            &["agent", "deactivate-processor"],
            "deactivate",
            ManagementControl,
            "deactivate-processor @agent",
            &[control("deactivate-processor", "")],
        ),
    ),
    case(
        &["invocation", "get"],
        "by-id",
        InvocationGrant,
        "read-invocation @invocation:id",
        &[INVOCATION_READ],
    ),
    selected(
        "tool",
        case(
            &["invocation", "get"],
            "by-tool-key",
            InvocationGrant,
            "read-invocation @invocation:idempotency-key",
            &[INVOCATION_READ],
        ),
    ),
    selected(
        "agent",
        case(
            &["invocation", "get"],
            "by-agent-key",
            InvocationGrant,
            "read-invocation @invocation:idempotency-key",
            &[INVOCATION_READ],
        ),
    ),
    // The case without the grant is a visibility test that needs the scope
    // and the filter of `list-invocations`.
    case(
        &["invocation", "list"],
        "list",
        InvocationGrant,
        "list-invocations @agent",
        &[(
            grant("invocation", "read", On::TargetInvocations, ""),
            LooksLike::Pending(
                "GOL-1404: a listing returns only the invocations that `invocation : read` covers",
            ),
        )],
    ),
    recorded(
        Record::Requester("CancelPendingInvocation"),
        case(
            &["invocation", "cancel"],
            "by-id",
            InvocationGrant,
            "cancel-invocation @invocation:id",
            &[INVOCATION_CANCEL],
        ),
    ),
    recorded(
        Record::Requester("CancelPendingInvocation"),
        selected(
            "tool",
            case(
                &["invocation", "cancel"],
                "by-tool-key",
                InvocationGrant,
                "cancel-invocation @invocation:idempotency-key",
                &[INVOCATION_CANCEL],
            ),
        ),
    ),
    recorded(
        Record::Requester("CancelPendingInvocation"),
        selected(
            "agent",
            case(
                &["invocation", "cancel"],
                "by-agent-key",
                InvocationGrant,
                "cancel-invocation @invocation:idempotency-key",
                &[INVOCATION_CANCEL],
            ),
        ),
    ),
    case(
        &["invocation", "trace"],
        "read",
        ManagementRead,
        "read-agent-oplog @agent",
        &[OPLOG_READ],
    ),
    // The timeline of an invocation reads the oplog of the agent that its ID
    // names.
    case(
        &["invocation", "timeline"],
        "read",
        ManagementRead,
        "read-agent-oplog @agent",
        &[OPLOG_READ],
    ),
    // The diff of the agents that the two invocation IDs name, once on each.
    case(
        &["invocation", "diff"],
        "read",
        ManagementRead,
        "read-agent-oplog @agent",
        &[OPLOG_READ],
    ),
    case(
        &["invocation", "retry"],
        "method",
        InvocationGrant,
        "retry-agent-invocation @invocation:id @agent",
        &[INVOCATION_READ, RETRY_INVOKE],
    ),
    selected(
        "invocation_id=recorded-hosted-tool",
        case(
            &["invocation", "retry"],
            "hosted-tool",
            ExecClass,
            HOSTED_START,
            EXEC,
        ),
    ),
    case(&["ssh"], "session", ExecClass, HOSTED_START, SESSION_EXEC),
    case(
        &["tool", "invoke"],
        "standalone-start",
        InvocationGrant,
        "invoke-tool @tool | if tool-reads-static-file-config: pending catalog operation",
        &[TOOL_INVOKE_RUN],
    ),
    selected(
        "agent",
        case(
            &["tool", "invoke"],
            "hosted-start",
            ExecClass,
            HOSTED_START,
            EXEC,
        ),
    ),
    selected(
        "tool_args=tool-help",
        case(
            &["tool", "invoke"],
            "standalone-help",
            ManagementRead,
            "view-tool @tool",
            &[TOOL_VIEW],
        ),
    ),
    selected(
        "agent, tool_args=tool-help",
        case(
            &["tool", "invoke"],
            "hosted-help",
            ManagementRead,
            "view-hosted-tool @agent @tool",
            VIEW_HOSTED_TOOL,
        ),
    ),
];

// ── Spelling the table's modes ───────────────────────────────────────

fn kebab(debug: impl std::fmt::Debug) -> String {
    let debug = format!("{debug:?}");
    let mut spelled = String::new();
    for (index, character) in debug.chars().enumerate() {
        if character.is_uppercase() {
            if index > 0 {
                spelled.push('-');
            }
            spelled.extend(character.to_lowercase());
        } else {
            spelled.push(character);
        }
    }
    spelled
}

fn spell_targets(targets: &[Target]) -> String {
    targets
        .iter()
        .map(|target| match target {
            Target::Invocation(selector) => format!("@invocation:{}", kebab(selector)),
            target => format!("@{}", kebab(target)),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn spell_operation(operation: CatalogOperation, targets: &[Target]) -> String {
    format!("{} {}", operation.name(), spell_targets(targets))
}

fn spell_selectors(selectors: &[Selector], separator: &str) -> String {
    if selectors.is_empty() {
        return "default".to_string();
    }
    selectors
        .iter()
        .map(|selector| match selector {
            Selector::Given(arg) => arg.to_string(),
            Selector::Value(arg, values) => format!("{arg}={}", values.join("|")),
            Selector::ToolHelp(arg) => format!("{arg}=tool-help"),
            Selector::SavedStart(arg) => format!("{arg}=saved-start"),
            Selector::RecordsHostedTool(arg) => format!("{arg}=recorded-hosted-tool"),
        })
        .collect::<Vec<_>>()
        .join(separator)
}

fn spell_mode(mode: &Mode) -> String {
    let mut spelled = spell_operation(mode.operation, mode.targets);
    if let Some(when) = mode.pending_shape {
        spelled.push_str(&format!(" | if {}: pending catalog operation", kebab(when)));
    }
    match mode.marked {
        Marked::Same => {}
        Marked::Instead(operation) => spelled.push_str(&format!(" | marked: {}", operation.name())),
        Marked::Refused => spelled.push_str(" | marked: refused"),
    }
    spelled
}

// ── Coverage ────────────────────────────────────────────────────────────

fn key(path: &[&str], mode: &str) -> (String, String) {
    (path.join(" "), mode.to_string())
}

/// The grant text of a resource of this kind: none, every resource, or one.
fn resource_fits(kind: ResourceKind, resource: &str) -> bool {
    match kind {
        ResourceKind::None => resource.is_empty(),
        ResourceKind::All => resource == "*",
        _ => !resource.is_empty() && resource != "*",
    }
}

/// What the grant for a part on `target` is on: the tool by name, the
/// invocations of the addressed owner (agent or tool) for an invocation
/// verb, the target agent, or the target's type for a new agent and a
/// listing.
fn grant_owner(target: Target, class: &str) -> On {
    match target {
        Target::Tool => On::Tool,
        _ if class == "invocation" => On::TargetInvocations,
        Target::Agent => On::Target,
        Target::NewAgent | Target::Environment => On::TargetType,
        Target::Invocation(_) => On::TargetInvocations,
    }
}

/// The command table classes each mode as the audit records it: the
/// operation of a management read or control is audited when it is allowed,
/// and the operation of an invocation or a hosted exec is audited only when it
/// is denied (`audited_when_allowed`).
#[test]
fn management_command_classes_match_the_audit_policy() {
    let problems = COMMAND_TABLE
        .iter()
        .flat_map(|row| row.modes.iter().map(move |mode| (row, mode)))
        .filter(|(_, mode)| {
            let management = matches!(
                mode.class,
                CommandClass::ManagementRead | CommandClass::ManagementControl
            );
            management != audited_when_allowed(mode.operation)
        })
        .map(|(row, mode)| {
            format!(
                "`{}` mode `{}` is {:?}, but an allowed `{}` is {}",
                row.path.join(" "),
                mode.name,
                mode.class,
                mode.operation,
                if audited_when_allowed(mode.operation) {
                    "audited"
                } else {
                    "not audited"
                }
            )
        })
        .collect::<Vec<_>>();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every mode of the command table has one case that classifies it as the
/// plan does, and the cases of a row are in the order of its modes. The grants of each case are one for each part of its
/// operation, in the order of the parts, with the part's class, verb and
/// resource form, on what the part's target names. Only a part on a tool by
/// name, which is not a 5.3 Rule 21 kind, has a `403`. Every control and
/// every invocation cancel names the record of its caller.
#[test]
fn management_every_command_mode_has_a_case() {
    let mut problems = Vec::new();
    let modes = COMMAND_TABLE
        .iter()
        .flat_map(|row| row.modes.iter().map(move |mode| (row, mode)))
        .collect::<Vec<_>>();
    let mode_keys = modes
        .iter()
        .map(|(row, mode)| key(row.path, mode.name))
        .collect::<BTreeSet<_>>();

    let mut case_keys = BTreeSet::new();
    for case in CASES {
        if !case_keys.insert(key(case.path, case.mode)) {
            problems.push(format!(
                "`{}` mode `{}` has two cases",
                case.path.join(" "),
                case.mode
            ));
        }
    }
    for (path, mode) in mode_keys.difference(&case_keys) {
        problems.push(format!("`{path}` mode `{mode}` has no case"));
    }
    for (path, mode) in case_keys.difference(&mode_keys) {
        problems.push(format!("the case of `{path}` mode `{mode}` has no row"));
    }
    // The last mode whose selectors apply is the mode, so the order of a
    // row's modes decides which operation an argument selects.
    for row in COMMAND_TABLE {
        let table_order = row.modes.iter().map(|mode| mode.name).collect::<Vec<_>>();
        let case_order = CASES
            .iter()
            .filter(|case| case.path == row.path)
            .map(|case| case.mode)
            .collect::<Vec<_>>();
        if table_order != case_order {
            problems.push(format!(
                "`{}` has the modes {table_order:?} in this order, the plan says {case_order:?}",
                row.path.join(" ")
            ));
        }
    }

    for (row, mode) in &modes {
        let at = format!("`{}` mode `{}`", row.path.join(" "), mode.name);
        let Some(case) = CASES
            .iter()
            .find(|case| case.path == row.path && case.mode == mode.name)
        else {
            continue;
        };
        let selected_by = spell_selectors(mode.selected_by, ", ");
        if case.selected_by != selected_by {
            problems.push(format!(
                "{at} is selected by `{selected_by}`, the plan says `{}`",
                case.selected_by
            ));
        }
        if case.class != mode.class {
            problems.push(format!(
                "{at} is {:?}, the plan says {:?}",
                mode.class, case.class
            ));
        }
        let records_the_caller =
            mode.class == CommandClass::ManagementControl || row.path == ["invocation", "cancel"];
        match case.record {
            _ if !records_the_caller => {
                if case.record != NOT_A_CONTROL {
                    problems.push(format!(
                        "{at} is not a control, but the plan records {:?}",
                        case.record
                    ));
                }
            }
            Record::Requester(_) => {}
            Record::None(reason) => {
                if !NO_RECORD_REASONS.contains(&reason) {
                    problems.push(format!(
                        "{at} is a control, but the plan records no caller for `{reason}`"
                    ));
                }
            }
        }
        let actual = spell_mode(mode);
        if actual != case.operation {
            problems.push(format!(
                "{at} is `{actual}`, the plan says `{}`",
                case.operation
            ));
            continue;
        }
        let parts = mode.operation.parts();
        if case.grants.len() != parts.len() || mode.targets.len() != parts.len() {
            problems.push(format!(
                "{at} has {} parts and {} targets, the plan grants {}",
                parts.len(),
                mode.targets.len(),
                case.grants.len()
            ));
            continue;
        }
        for ((part, target), (grant, looks_like)) in parts.iter().zip(mode.targets).zip(case.grants)
        {
            let part_verb = (part.verb.class().name(), part.verb.name());
            if part_verb != (grant.class, grant.verb) {
                problems.push(format!(
                    "{at} has the part `{} : {}`, the plan grants `{} : {}` in its place",
                    part_verb.0, part_verb.1, grant.class, grant.verb
                ));
                continue;
            }
            if !resource_fits(part.resource, grant.resource) {
                problems.push(format!(
                    "{at} grants `{} : {}` on `{}`, which a {:?} resource does not take",
                    grant.class, grant.verb, grant.resource, part.resource
                ));
            }
            if grant.on != grant_owner(*target, grant.class) {
                problems.push(format!(
                    "{at} grants `{} : {}` on {:?}, but the part's target is {target:?}",
                    grant.class, grant.verb, grant.on
                ));
            }
            if (*target == Target::Tool) != (*looks_like == LooksLike::Forbidden) {
                problems.push(format!(
                    "{at} denies `{} : {}` on {target:?} as {looks_like:?}, but only a part on a tool by name is a `403`",
                    grant.class, grant.verb
                ));
            }
            if let LooksLike::Pending(reason) = looks_like
                && !reason.contains("GOL-")
            {
                problems.push(format!(
                    "{at} is pending on `{reason}`, which names no issue"
                ));
            }
        }
    }

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
