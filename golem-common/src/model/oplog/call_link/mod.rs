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

//! The link from a call that an agent's oplog records to the invocation that the call started
//! in another agent.
//!
//! The `Start` of an agent call records the callee agent, the method and the callee's request
//! key. The callee derives its invocation ID from that key with [`InvocationRequestKey::finalize`],
//! so an awaited call gives the callee's invocation ID once the callee's fingerprint is known. The
//! `End` of a `trigger` and of a `schedule` records the callee's invocation ID itself.

use crate::base_model::caller::PublicPrincipal;
use crate::model::environment::EnvironmentId;
use crate::model::oplog::PublicAgentInvocation;
use crate::model::oplog::host_functions::HostFunctionName;
use crate::model::oplog::host_functions::{
    GolemRpcWasmRpcInvokeAndAwaitResult, GolemRpcWasmRpcSchedule, GolemRpcWasmRpcTrigger,
    GolemToolRpcSchedule, GolemToolRpcTrigger, host_request_from_typed_schema_value,
    host_response_from_typed_schema_value,
};
use crate::model::oplog::public_oplog_entry::{CreateParams, EndParams, StartParams};
use crate::model::oplog::{HostPayloadPair, HostRequest, HostResponse};
use crate::model::{
    AgentFingerprint, AgentId, InvocationOperation, InvocationRequestKey, OwnedInvocationId,
};

/// How an agent called another agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCallKind {
    Await,
    Trigger,
    Schedule,
}

/// One call of an agent method that a `Start` records.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentCall {
    pub kind: AgentCallKind,
    pub agent_id: AgentId,
    pub method_name: String,
    request_key: InvocationRequestKey,
}

impl AgentCall {
    /// The agent call that `start` records, or `None` when `start` is not an agent call.
    pub fn from_start(start: &StartParams) -> Result<Option<Self>, String> {
        let kind = match start.function_name.as_str() {
            GolemRpcWasmRpcInvokeAndAwaitResult::FQFN => AgentCallKind::Await,
            GolemRpcWasmRpcTrigger::FQFN => AgentCallKind::Trigger,
            GolemRpcWasmRpcSchedule::FQFN => AgentCallKind::Schedule,
            _ => return Ok(None),
        };
        let Some(request) = &start.request else {
            return Err(format!(
                "the agent call {} has no request",
                start.function_name
            ));
        };
        let (agent_id, method_name, request_key) =
            match host_request_from_typed_schema_value(&start.function_name, request.clone())? {
                HostRequest::GolemRpcInvoke(request) => (
                    request.remote_agent_id,
                    request.method_name,
                    request.request_key,
                ),
                HostRequest::GolemRpcScheduledInvocation(request) => (
                    request.remote_agent_id,
                    request.method_name,
                    request.request_key,
                ),
                other => {
                    return Err(format!(
                        "the agent call {} has an unexpected request: {other:?}",
                        start.function_name
                    ));
                }
            };
        Ok(Some(Self {
            kind,
            agent_id,
            method_name,
            request_key,
        }))
    }

    /// The invocation ID of an awaited call's callee, whose fingerprint is `fingerprint`: the
    /// ID that the callee derives from the call's request key when it accepts the call.
    pub fn awaited_invocation_id(&self, fingerprint: AgentFingerprint) -> OwnedInvocationId {
        self.request_key
            .finalize(self.agent_id, fingerprint, &self.method_name)
    }

    /// The invocation ID that the `End` of a trigger or a schedule records: `None` when the
    /// call failed, and for an awaited call, whose `End` records no ID.
    pub fn accepted_invocation_id(
        &self,
        end: &EndParams,
    ) -> Result<Option<OwnedInvocationId>, String> {
        let fqfn = match self.kind {
            AgentCallKind::Await => return Ok(None),
            AgentCallKind::Trigger => GolemRpcWasmRpcTrigger::FQFN,
            AgentCallKind::Schedule => GolemRpcWasmRpcSchedule::FQFN,
        };
        let Some(response) = &end.response else {
            return Err(format!("the agent call {fqfn} has no response"));
        };
        match host_response_from_typed_schema_value(fqfn, response.clone())? {
            HostResponse::GolemRpcInvocationAccepted(response) => Ok(response.result.ok()),
            other => Err(format!(
                "the agent call {fqfn} has an unexpected response: {other:?}"
            )),
        }
    }
}

/// One trigger or schedule of a tool that a `Start` records. The tool runs as an invocation in the
/// agent of the caller. The request records no request key, so only the `End` gives the
/// invocation ID.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// `Trigger` or `Schedule`.
    pub kind: AgentCallKind,
    pub tool_name: String,
    pub command_path: Vec<String>,
}

impl ToolCall {
    /// The tool call that `start` records, or `None` when `start` is not a tool trigger or
    /// schedule.
    pub fn from_start(start: &StartParams) -> Result<Option<Self>, String> {
        let kind = match start.function_name.as_str() {
            GolemToolRpcTrigger::FQFN => AgentCallKind::Trigger,
            GolemToolRpcSchedule::FQFN => AgentCallKind::Schedule,
            _ => return Ok(None),
        };
        let Some(request) = &start.request else {
            return Err(format!(
                "the tool call {} has no request",
                start.function_name
            ));
        };
        let invocation =
            match host_request_from_typed_schema_value(&start.function_name, request.clone())? {
                HostRequest::GolemToolInvoke(request) => request,
                HostRequest::GolemToolSchedule(request) => request.invocation,
                other => {
                    return Err(format!(
                        "the tool call {} has an unexpected request: {other:?}",
                        start.function_name
                    ));
                }
            };
        Ok(Some(Self {
            kind,
            tool_name: invocation.tool_name,
            command_path: invocation.command_path,
        }))
    }

    /// The operation of the tool invocation, as its `AgentInvocationStarted` entry gives it.
    pub fn operation(&self) -> String {
        InvocationOperation::tool_operation(&self.tool_name, &self.command_path)
    }

    /// The invocation ID that the `End` of a tool trigger or schedule records: `None` when the
    /// call failed. A trigger and a schedule have the same response.
    pub fn accepted_invocation_id(end: &EndParams) -> Result<Option<OwnedInvocationId>, String> {
        let fqfn = GolemToolRpcTrigger::FQFN;
        let Some(response) = &end.response else {
            return Err(format!("the tool call {fqfn} has no response"));
        };
        match host_response_from_typed_schema_value(fqfn, response.clone())? {
            HostResponse::GolemToolInvocationAccepted(response) => Ok(response.result.ok()),
            other => Err(format!(
                "the tool call {fqfn} has an unexpected response: {other:?}"
            )),
        }
    }
}

/// How an oplog entry links its agent to another agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentLinkKind {
    /// An awaited call or a trigger of an agent method.
    RpcInvoke,
    /// A scheduled call of an agent method.
    RpcScheduled,
    /// A call of an agent method that the host denied before it ran.
    RpcRejected,
    /// A client that creates its target agent, or binds to it and creates it when it is missing.
    RpcCreate,
    /// A client that binds to an existing incarnation of its target agent.
    RpcActivate,
    /// One side of a fork.
    Fork,
    /// The agent that created the agent, or that called the invocation.
    Parent,
}

/// A link that one oplog entry records: its kind and the agent that it names.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentLink {
    pub kind: AgentLinkKind,
    pub target: AgentId,
    /// The fingerprint of the target's incarnation that the entry records.
    pub fingerprint: Option<AgentFingerprint>,
    /// The environment of the target that the entry records.
    pub environment_id: Option<EnvironmentId>,
}

impl AgentLink {
    fn to(kind: AgentLinkKind, target: AgentId) -> Self {
        Self {
            kind,
            target,
            fingerprint: None,
            environment_id: None,
        }
    }
}

/// What the `End` of a link call records: the links whose target only the `End` names, and the
/// fingerprint and the environment of the target that its `Start` names.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EndLinks {
    pub links: Vec<AgentLink>,
    pub fingerprint: Option<AgentFingerprint>,
    pub environment_id: Option<EnvironmentId>,
}

/// The host functions that link an agent to another agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkFunction {
    Invoke,
    Schedule,
    Upsert,
    GetById,
    Create,
    PrepareInvocation,
    ForkWorker,
    Fork,
}

/// The link function of a host function name. A test requires every `golem::rpc` and
/// `golem::api` host function to be a link function or a listed non-link function.
fn link_function(function_name: &str) -> Option<LinkFunction> {
    match HostFunctionName::from(function_name) {
        HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
        | HostFunctionName::GolemRpcWasmRpcTrigger => Some(LinkFunction::Invoke),
        HostFunctionName::GolemRpcWasmRpcSchedule => Some(LinkFunction::Schedule),
        HostFunctionName::GolemRpcWasmRpcUpsert => Some(LinkFunction::Upsert),
        HostFunctionName::GolemRpcWasmRpcGetById => Some(LinkFunction::GetById),
        HostFunctionName::GolemRpcWasmRpcCreate => Some(LinkFunction::Create),
        HostFunctionName::GolemRpcWasmRpcPrepareInvocation => Some(LinkFunction::PrepareInvocation),
        HostFunctionName::GolemApiForkWorker => Some(LinkFunction::ForkWorker),
        HostFunctionName::GolemApiFork => Some(LinkFunction::Fork),
        _ => None,
    }
}

/// `true` when a `Start` or an `End` of `function_name` can record a link or the incarnation of
/// a link target, so that an entry of it that a reader cannot read has unknown links.
pub fn is_link_function(function_name: &str) -> bool {
    link_function(function_name).is_some()
}

/// The links that `start` records. A denied call of an agent method is a rejected call: the
/// callee never started it.
pub fn start_links(start: &StartParams) -> Result<Vec<AgentLink>, String> {
    let Some(function) = link_function(&start.function_name) else {
        return Ok(vec![]);
    };
    if function == LinkFunction::Fork || function == LinkFunction::Create {
        // The `End` records the target.
        return Ok(vec![]);
    }
    let Some(request) = &start.request else {
        return Err(format!("the call {} has no request", start.function_name));
    };
    let request = host_request_from_typed_schema_value(&start.function_name, request.clone())?;
    let denied = start.denial.is_some();
    let call_kind = |kind| {
        if denied {
            AgentLinkKind::RpcRejected
        } else {
            kind
        }
    };
    let links = match (function, request) {
        (LinkFunction::Invoke, HostRequest::GolemRpcInvoke(request)) => vec![AgentLink::to(
            call_kind(AgentLinkKind::RpcInvoke),
            request.remote_agent_id,
        )],
        (LinkFunction::Schedule, HostRequest::GolemRpcScheduledInvocation(request)) => {
            vec![AgentLink::to(
                call_kind(AgentLinkKind::RpcScheduled),
                request.remote_agent_id,
            )]
        }
        (LinkFunction::Upsert, HostRequest::GolemRpcCreate(request)) => {
            vec![AgentLink::to(
                AgentLinkKind::RpcCreate,
                request.remote_agent_id,
            )]
        }
        (LinkFunction::GetById, HostRequest::GolemRpcGetById(request)) => {
            vec![AgentLink::to(
                AgentLinkKind::RpcActivate,
                request.remote_agent_id,
            )]
        }
        (LinkFunction::PrepareInvocation, HostRequest::GolemRpcPrepareInvocation(request)) => {
            vec![AgentLink::to(
                AgentLinkKind::RpcActivate,
                request.remote_agent_id,
            )]
        }
        (LinkFunction::ForkWorker, HostRequest::GolemApiForkAgent(request)) => vec![
            AgentLink::to(AgentLinkKind::Fork, request.source_agent_id),
            AgentLink::to(AgentLinkKind::Fork, request.target_agent_id),
        ],
        (_, other) => {
            return Err(format!(
                "the call {} has an unexpected request: {other:?}",
                start.function_name
            ));
        }
    };
    Ok(links)
}

/// What the `End` of a call of `function_name`, the function of its `Start`, records about its
/// link target. A nil fingerprint is not a recorded fingerprint.
pub fn end_links(function_name: &str, end: &EndParams) -> Result<EndLinks, String> {
    let Some(function) = link_function(function_name) else {
        return Ok(EndLinks::default());
    };
    if matches!(
        function,
        LinkFunction::Invoke | LinkFunction::Schedule | LinkFunction::ForkWorker
    ) {
        return Ok(EndLinks::default());
    }
    let Some(response) = &end.response else {
        return Err(format!("the call {function_name} has no response"));
    };
    let response = host_response_from_typed_schema_value(function_name, response.clone())?;
    let recorded = |fingerprint: AgentFingerprint| (!fingerprint.0.is_nil()).then_some(fingerprint);
    let links = match (function, response) {
        (LinkFunction::Upsert, HostResponse::GolemRpcCreate(response)) => EndLinks {
            links: vec![],
            fingerprint: response.result.ok().and_then(recorded),
            environment_id: Some(response.target_environment_id),
        },
        (LinkFunction::GetById, HostResponse::GolemRpcCreated(response)) => EndLinks {
            links: vec![],
            fingerprint: response
                .result
                .ok()
                .and_then(|(_, fingerprint)| recorded(fingerprint)),
            environment_id: Some(response.target_environment_id),
        },
        (LinkFunction::Create, HostResponse::GolemRpcCreated(response)) => EndLinks {
            links: match response.result {
                Ok((agent_id, fingerprint)) => vec![AgentLink {
                    kind: AgentLinkKind::RpcCreate,
                    target: agent_id,
                    fingerprint: recorded(fingerprint),
                    environment_id: Some(response.target_environment_id),
                }],
                Err(_) => vec![],
            },
            fingerprint: None,
            environment_id: None,
        },
        (LinkFunction::PrepareInvocation, HostResponse::GolemRpcPrepareInvocation(response)) => {
            EndLinks {
                links: vec![],
                fingerprint: response.result.ok().and_then(recorded),
                environment_id: None,
            }
        }
        (LinkFunction::Fork, HostResponse::GolemApiFork(response)) => EndLinks {
            links: response
                .forked_agent_id
                .filter(|_| response.result.is_ok())
                .map(|target| AgentLink::to(AgentLinkKind::Fork, target))
                .into_iter()
                .collect(),
            fingerprint: None,
            environment_id: None,
        },
        (_, other) => {
            return Err(format!(
                "the call {function_name} has an unexpected response: {other:?}"
            ));
        }
    };
    Ok(links)
}

/// The link to the agent that created the agent of `create`.
pub fn create_links(create: &CreateParams) -> Vec<AgentLink> {
    create
        .parent
        .map(|parent| AgentLink::to(AgentLinkKind::Parent, parent))
        .into_iter()
        .collect()
}

/// The link to the agent that called the invocation that `invocation` starts: the immediate
/// caller, when it is an agent.
pub fn invocation_links(invocation: &PublicAgentInvocation) -> Vec<AgentLink> {
    let caller = match invocation {
        PublicAgentInvocation::AgentInitialization(params) => &params.caller,
        PublicAgentInvocation::AgentMethodInvocation(params) => &params.caller,
        PublicAgentInvocation::ExternalTool(params) => &params.caller,
        PublicAgentInvocation::WebhookDelivery(params) => &params.caller,
        // Golem starts these invocations itself.
        PublicAgentInvocation::SaveSnapshot(_)
        | PublicAgentInvocation::LoadSnapshot(_)
        | PublicAgentInvocation::ProcessOplogEntries(_)
        | PublicAgentInvocation::ManualUpdate(_) => return vec![],
    };
    match &caller.immediate {
        PublicPrincipal::Agent(agent) => vec![AgentLink {
            kind: AgentLinkKind::Parent,
            target: agent.agent_id,
            fingerprint: None,
            environment_id: Some(agent.environment_id),
        }],
        PublicPrincipal::User(_)
        | PublicPrincipal::Account(_)
        | PublicPrincipal::Tool(_)
        | PublicPrincipal::Anonymous(_) => vec![],
    }
}

#[cfg(test)]
mod tests;
