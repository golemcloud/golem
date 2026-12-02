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

//! The caller of every call that an agent or tool makes: the agents it calls, the agents it
//! creates, schedules and forks, and the tools it calls.

use super::InvocationKey;
use super::durability::{ClassifiedHostError, HostFailureKind};
use super::execution_state::Invocations;
use golem_common::model::caller::{Caller, Principal, ToolPrincipal};
use std::collections::HashMap;

/// The callers of the invocations of one Store, kept from the start of each invocation's call
/// while the invocation is open or one of its tasks still lives. A task that waits on in-guest
/// state belongs to the invocation that started it, also after that invocation settled (1.2
/// Rules 8 and 18), so it keeps that invocation's caller (5.2 Rule 9).
#[derive(Default)]
pub(in crate::durable_host) struct InvocationCallers(HashMap<InvocationKey, Caller>);

impl InvocationCallers {
    /// Keeps `caller` for the invocation `key`, and forgets the callers of the other invocations
    /// that `needed` rejects: closed invocations none of whose tasks lives.
    pub(in crate::durable_host) fn keep(
        &mut self,
        key: InvocationKey,
        caller: &Caller,
        needed: impl Fn(InvocationKey) -> bool,
    ) {
        self.0.retain(|kept, _| *kept != key && needed(*kept));
        if key != InvocationKey::AgentLevel {
            self.0.insert(key, caller.clone());
        }
    }
}

/// An open invocation that has no caller: the executor never installed one.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::durable_host) struct MissingCaller(pub InvocationKey);

impl MissingCaller {
    /// The error that the code of such an invocation gets when it reads its caller: a permanent
    /// host failure, so that the invocation fails instead of acting with a caller that nobody
    /// installed.
    pub(in crate::durable_host) fn into_host_error(self) -> anyhow::Error {
        anyhow::Error::new(ClassifiedHostError {
            kind: HostFailureKind::Permanent,
            message: format!(
                "the open invocation {:?} has no caller: the executor installed none",
                self.0
            ),
        })
    }
}

/// The caller of the code that runs now (5.2 Rules 9 and 12; 1.2 Rules 8 and 18), from the
/// invocation that the code is attributed to (`attributed`), or, for code that no guest task or
/// store task runs, the invocation that the loop runs:
///
/// - the code of an open invocation has that invocation's caller;
/// - a task of an invocation that settled still belongs to that invocation, and has the caller
///   that the invocation was called with;
/// - code that no invocation started (agent-level work, and the loop's own work between
///   invocations) is the agent itself in both roles.
///
/// It never answers with the caller of another invocation that runs at the same time.
pub(in crate::durable_host) fn running_code_caller(
    invocations: &Invocations,
    callers: &InvocationCallers,
    attributed: Option<InvocationKey>,
    agent: impl FnOnce() -> Principal,
) -> Result<Caller, MissingCaller> {
    let key = attributed.unwrap_or_else(|| invocations.loop_key());
    if invocations.is_open(key) {
        return invocations
            .get(Some(key))
            .caller
            .clone()
            .ok_or(MissingCaller(key));
    }
    let settled = attributed
        .filter(|key| *key != InvocationKey::AgentLevel)
        .and_then(|key| callers.0.get(&key));
    Ok(settled.cloned().unwrap_or_else(|| Caller::entry(agent())))
}

/// How the code of one Store appears to the agents and tools that it calls.
#[derive(Clone, Debug)]
pub(crate) enum CallingCode {
    /// The agent's own Store: the agent.
    Agent(Principal),
    /// A tool body, or a middleware layer of a call to this tool: the tool.
    Tool(ToolPrincipal),
    /// The built-in shell. A command that it runs is a call of the agent or tool that calls or
    /// hosts it. `host` is the hosting agent, or `None` for a standalone tool invocation.
    Shell { host: Option<Principal> },
}

/// The caller of a call that the code of a Store makes inside an invocation with the caller
/// `invocation`: the same original caller and tokens, and the calling agent or tool as the
/// immediate caller. The shell never appears as a caller: its commands get the caller of the
/// agent or tool that called it, or, when an entry point called it on an agent, that agent as
/// the immediate caller.
pub(crate) fn outgoing_caller(invocation: &Caller, code: &CallingCode) -> Caller {
    match code {
        CallingCode::Agent(agent) => invocation.propagate(agent.clone()),
        CallingCode::Tool(tool) => invocation.propagate(Principal::Tool(tool.clone())),
        CallingCode::Shell { host } => match (&invocation.immediate, host) {
            // An agent or a tool called the shell: the command is its call.
            (Principal::Agent(_) | Principal::Tool(_), _) => invocation.clone(),
            // An entry point started the shell on an agent: the command is the agent's call.
            (_, Some(host)) => invocation.propagate(host.clone()),
            // A standalone shell hosts no agent, so the entry caller stays.
            (_, None) => invocation.clone(),
        },
    }
}

#[cfg(test)]
mod tests;
