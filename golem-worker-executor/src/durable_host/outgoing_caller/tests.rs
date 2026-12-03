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

use super::{CallingCode, InvocationCallers, MissingCaller, outgoing_caller, running_code_caller};
use crate::durable_host::InvocationKey;
use crate::durable_host::execution_state::Invocations;
use crate::test_callers::{TEST_ISSUER, agent_principal, sample_caller, user_principal};
use golem_common::model::InvocationId;
use golem_common::model::caller::{Caller, Principal, ToolPrincipal};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::tool::ToolName;
use test_r::test;
use uuid::Uuid;

fn agent(name: &str) -> Principal {
    agent_principal(crate::test_agent_id(name))
}

fn tool(name: &str) -> ToolPrincipal {
    ToolPrincipal {
        issuer: TEST_ISSUER.to_string(),
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
        tool_name: ToolName::try_from(name).unwrap(),
    }
}

/// `U` with the tokens of the sample caller in both roles: the caller at an entry point.
fn entry_by_user() -> Caller {
    Caller {
        original: user_principal(),
        immediate: user_principal(),
        tokens: sample_caller().tokens,
    }
}

fn with_immediate(immediate: Principal) -> Caller {
    Caller {
        immediate,
        ..entry_by_user()
    }
}

#[test]
fn outgoing_caller_table() {
    let a = agent("a");
    let t = Principal::Tool(tool("report"));
    let rows: Vec<(&str, Caller, CallingCode, Caller)> = vec![
        (
            "the agent called at an entry point by U",
            entry_by_user(),
            CallingCode::Agent(a.clone()),
            with_immediate(a.clone()),
        ),
        (
            "the agent called by another agent for U",
            with_immediate(agent("b")),
            CallingCode::Agent(a.clone()),
            with_immediate(a.clone()),
        ),
        (
            "an update of another agent that A requests for U",
            entry_by_user(),
            CallingCode::Agent(a.clone()),
            with_immediate(a.clone()),
        ),
        (
            "a tool called by A for U",
            with_immediate(a.clone()),
            CallingCode::Tool(tool("report")),
            with_immediate(t.clone()),
        ),
        (
            "a middleware layer of a call to the tool, which A made for U",
            with_immediate(a.clone()),
            CallingCode::Tool(tool("report")),
            with_immediate(t.clone()),
        ),
        (
            "the shell called by A for U",
            with_immediate(a.clone()),
            CallingCode::Shell {
                host: Some(a.clone()),
            },
            with_immediate(a.clone()),
        ),
        (
            "the shell called by tool T, which A hosts",
            with_immediate(t.clone()),
            CallingCode::Shell {
                host: Some(a.clone()),
            },
            with_immediate(t.clone()),
        ),
        (
            "the shell started on A by U at an entry point",
            entry_by_user(),
            CallingCode::Shell {
                host: Some(a.clone()),
            },
            with_immediate(a.clone()),
        ),
        (
            "the shell started on A by an anonymous caller",
            Caller::anonymous(),
            CallingCode::Shell {
                host: Some(a.clone()),
            },
            Caller {
                original: Principal::Anonymous,
                immediate: a.clone(),
                tokens: Vec::new(),
            },
        ),
        (
            "a standalone shell started by U",
            entry_by_user(),
            CallingCode::Shell { host: None },
            entry_by_user(),
        ),
    ];
    for (row, invocation, code, expected) in rows {
        let actual = outgoing_caller(&invocation, &code);
        assert_eq!(actual, expected, "{row}");
        assert_eq!(actual.tokens, invocation.tokens, "{row}: tokens");
    }
}

/// The code that makes agent calls, creates, schedules, forks and tool calls builds no caller of
/// its own: each such caller comes from `DurableWorkerCtx::outgoing_caller`.
#[test]
fn outgoing_callers_come_from_one_function() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/durable_host");
    let mut found = Vec::new();
    let mut scanned = 0;
    for directory in ["rpc", "tool", "golem"] {
        let mut pending = vec![root.join(directory)];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "tests") {
                    continue;
                }
                for entry in std::fs::read_dir(&path).unwrap() {
                    pending.push(entry.unwrap().path());
                }
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if !name.ends_with(".rs") || name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            scanned += 1;
            let source = std::fs::read_to_string(&path).unwrap();
            let production = source
                .split("#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or_default();
            for (number, line) in production.lines().enumerate() {
                // A function that returns a `Caller` builds none: only a literal counts.
                let literal = line.contains("Caller {") && !line.contains("-> ");
                if literal
                    || ["Caller::entry(", "Caller::anonymous("]
                        .iter()
                        .any(|builder| line.contains(builder))
                {
                    found.push(format!(
                        "{}:{}: {}",
                        path.strip_prefix(&root).unwrap().display(),
                        number + 1,
                        line.trim()
                    ));
                }
            }
        }
    }
    assert!(scanned > 20, "scanned only {scanned} files");
    assert!(
        found.is_empty(),
        "callers built outside outgoing_caller:\n{}",
        found.join("\n")
    );
}

/// The invocations of one Store, and the callers kept for their tasks, as the executor keeps
/// them: each begun invocation is in flight and gets its caller at its start.
#[derive(Default)]
struct Store {
    invocations: Invocations,
    callers: InvocationCallers,
}

impl Store {
    /// Begins a new invocation called by `caller` as the one the loop runs, and returns its key.
    fn begin(&mut self, caller: &Caller) -> InvocationKey {
        let key = InvocationKey::Invocation(InvocationId(Uuid::new_v4()));
        self.invocations.begin(key);
        self.invocations.set_in_flight(key, true);
        self.invocations.loop_entry_mut().caller = Some(caller.clone());
        let invocations = &self.invocations;
        self.callers
            .keep(key, caller, |kept| invocations.is_open(kept));
        key
    }

    fn caller_of(&self, attributed: Option<InvocationKey>) -> Result<Caller, MissingCaller> {
        running_code_caller(&self.invocations, &self.callers, attributed, || {
            agent("tally")
        })
    }
}

fn alice() -> Caller {
    entry_by_user()
}

fn bob() -> Caller {
    Caller::entry(agent("bob"))
}

#[test]
fn the_code_of_an_open_invocation_has_its_own_caller_beside_another_open_invocation() {
    let mut store = Store::default();
    let a = store.begin(&alice());
    let b = store.begin(&bob());
    assert_eq!(store.caller_of(Some(a)), Ok(alice()));
    assert_eq!(store.caller_of(Some(b)), Ok(bob()));
}

/// The loop runs B when a task of the settled invocation A runs. The task keeps A's caller; the
/// executor before this rule answered with B's.
#[test]
fn a_task_of_a_settled_invocation_keeps_its_caller_while_another_invocation_runs() {
    let mut store = Store::default();
    let a = store.begin(&alice());
    store.begin(&bob());
    store.invocations.close(a);
    assert!(!store.invocations.is_open(a));
    assert_eq!(store.caller_of(Some(a)), Ok(alice()));
}

#[test]
fn agent_level_work_is_the_agent_in_both_roles_while_an_invocation_runs() {
    let mut store = Store::default();
    store.begin(&bob());
    assert_eq!(
        store.caller_of(Some(InvocationKey::AgentLevel)),
        Ok(Caller::entry(agent("tally")))
    );
}

#[test]
fn the_loops_own_work_has_the_caller_of_the_open_invocation_it_runs_and_none_after_it() {
    let mut store = Store::default();
    let b = store.begin(&bob());
    assert_eq!(store.caller_of(None), Ok(bob()));
    store.invocations.close(b);
    assert_eq!(store.caller_of(None), Ok(Caller::entry(agent("tally"))));
}

#[test]
fn an_open_invocation_without_a_caller_is_missing_its_caller() {
    let mut invocations = Invocations::default();
    let key = InvocationKey::Invocation(InvocationId(Uuid::new_v4()));
    invocations.begin(key);
    assert_eq!(
        running_code_caller(
            &invocations,
            &InvocationCallers::default(),
            Some(key),
            || { agent("tally") }
        ),
        Err(MissingCaller(key))
    );
}

/// The code of an open invocation without a caller fails with a permanent error that names the
/// invocation: the invocation fails once, and it never acts as the agent itself.
#[test]
fn a_missing_caller_is_a_permanent_executor_error_that_names_the_invocation() {
    let key = InvocationKey::Invocation(InvocationId(Uuid::new_v4()));
    let error = MissingCaller(key).into_host_error();
    let classified = error
        .downcast_ref::<crate::durable_host::durability::ClassifiedHostError>()
        .expect("a classified host error");
    assert_eq!(
        classified.kind,
        crate::durable_host::durability::HostFailureKind::Permanent
    );
    assert!(
        classified.message.contains(&format!("{key:?}")),
        "{}",
        classified.message
    );
    let trap = crate::model::TrapType::from_error::<crate::workerctx::default::Context>(
        &error,
        golem_common::model::oplog::OplogIndex::INITIAL,
        golem_common::model::agent::AgentMode::Durable,
    );
    assert!(
        matches!(
            &trap,
            crate::model::TrapType::Error {
                error: golem_common::model::oplog::AgentError::PermanentError(_),
                ..
            }
        ),
        "{trap:?}"
    );
}

/// A settled invocation's caller is forgotten once none of its tasks lives; a task attributed to
/// it after that (which cannot happen) would be the agent.
#[test]
fn the_caller_of_a_settled_invocation_is_forgotten_once_its_last_task_ended() {
    let mut store = Store::default();
    let a = store.begin(&alice());
    store.invocations.close(a);
    store.begin(&bob());
    assert_eq!(store.caller_of(Some(a)), Ok(Caller::entry(agent("tally"))));
}
