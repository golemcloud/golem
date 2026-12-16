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

use crate::model::oplog::host_functions::{
    GolemRpcWasmRpcInvokeAndAwaitResult, GolemRpcWasmRpcSchedule, GolemRpcWasmRpcTrigger,
    host_request_from_typed_schema_value, host_response_from_typed_schema_value,
};
use crate::model::oplog::public_oplog_entry::{EndParams, StartParams};
use crate::model::oplog::{HostPayloadPair, HostRequest, HostResponse};
use crate::model::{AgentFingerprint, AgentId, InvocationRequestKey, OwnedInvocationId};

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

#[cfg(test)]
mod tests;
