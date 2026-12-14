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

use super::{AgentCall, AgentCallKind};
use crate::base_model::OplogIndex;
use crate::base_model::oplog::{DurableInvocationId, PublicDurableFunctionType};
use crate::model::oplog::host_functions::{
    GolemRpcWasmRpcInvokeAndAwaitResult, GolemRpcWasmRpcSchedule, GolemRpcWasmRpcTrigger,
};
use crate::model::oplog::payload::types::{SerializableDateTime, SerializableRpcError};
use crate::model::oplog::public_oplog_entry::{EndParams, StartParams};
use crate::model::oplog::{
    HostPayloadPair, HostRequest, HostRequestGolemRpcInvoke,
    HostRequestGolemRpcScheduledInvocation, HostResponse, HostResponseGolemRpcInvocationAccepted,
};
use crate::model::{
    AgentFingerprint, AgentId, IdempotencyKey, InvocationRequestKey, OwnedInvocationId, Timestamp,
};
use crate::schema::SchemaValue;
use golem_schema::Empty;
use test_r::test;
use uuid::Uuid;

const METHOD: &str = "charge";

fn callee() -> AgentId {
    AgentId(Uuid::from_u128(0x2222))
}

fn fingerprint() -> AgentFingerprint {
    AgentFingerprint(Uuid::from_u128(0x3333))
}

/// The key that the caller derives from its invocation and the call's `Start` index.
fn call_key() -> IdempotencyKey {
    IdempotencyKey::from_uuid(Uuid::from_u128(0x4444))
}

/// The invocation ID that the callee records when it accepts the call: it finalizes the
/// request key that the call sent with its own agent ID, its own fingerprint and the method.
fn recorded_by_callee() -> OwnedInvocationId {
    InvocationRequestKey::Internal(call_key()).finalize(callee(), fingerprint(), METHOD)
}

fn start(fqfn: &str, request: HostRequest) -> StartParams {
    StartParams {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: fqfn.to_string(),
        invocation_id: Some(DurableInvocationId::new(OplogIndex::from_u64(7), 0)),
        observational_owner: None,
        request: Some(request.into_typed_schema_value().unwrap()),
        durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
        span_started: None,
        denial: None,
    }
}

fn end(response: HostResponse) -> EndParams {
    EndParams {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(8),
        response: Some(response.into_typed_schema_value().unwrap()),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    }
}

fn invoke_request() -> HostRequest {
    HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
        remote_agent_id: callee(),
        request_key: InvocationRequestKey::Internal(call_key()),
        method_name: METHOD.to_string(),
        input: SchemaValue::Tuple { elements: vec![] },
        logical_streaming_origin: None,
        remote_agent_type: None,
        remote_agent_parameters: None,
        scope_card: None,
    })
}

fn schedule_request() -> HostRequest {
    HostRequest::GolemRpcScheduledInvocation(HostRequestGolemRpcScheduledInvocation {
        remote_agent_id: callee(),
        request_key: InvocationRequestKey::Internal(call_key()),
        method_name: METHOD.to_string(),
        input: SchemaValue::Tuple { elements: vec![] },
        datetime: SerializableDateTime {
            seconds: 1_800_000_000,
            nanoseconds: 0,
        },
        remote_agent_type: None,
        remote_agent_parameters: None,
    })
}

fn accepted(result: Result<OwnedInvocationId, SerializableRpcError>) -> HostResponse {
    HostResponse::GolemRpcInvocationAccepted(HostResponseGolemRpcInvocationAccepted { result })
}

#[test]
fn an_awaited_call_derives_the_id_that_the_callee_records() {
    let call = AgentCall::from_start(&start(
        GolemRpcWasmRpcInvokeAndAwaitResult::FQFN,
        invoke_request(),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(call.kind, AgentCallKind::Await);
    assert_eq!(call.agent_id, callee());
    assert_eq!(call.method_name, METHOD);
    assert_eq!(
        call.awaited_invocation_id(fingerprint()),
        recorded_by_callee()
    );
    // Another incarnation of the callee has another fingerprint, so another ID.
    assert_ne!(
        call.awaited_invocation_id(AgentFingerprint(Uuid::from_u128(0x5555))),
        recorded_by_callee()
    );
}

#[test]
fn a_trigger_and_a_schedule_give_the_id_that_the_callee_records() {
    for (fqfn, kind, request) in [
        (
            GolemRpcWasmRpcTrigger::FQFN,
            AgentCallKind::Trigger,
            invoke_request(),
        ),
        (
            GolemRpcWasmRpcSchedule::FQFN,
            AgentCallKind::Schedule,
            schedule_request(),
        ),
    ] {
        let call = AgentCall::from_start(&start(fqfn, request))
            .unwrap()
            .unwrap();
        assert_eq!(call.kind, kind);
        assert_eq!(call.agent_id, callee());
        assert_eq!(call.method_name, METHOD);
        // The executor records the callee's ID in the call's End.
        let recorded = end(accepted(Ok(recorded_by_callee())));
        assert_eq!(
            call.accepted_invocation_id(&recorded).unwrap(),
            Some(recorded_by_callee()),
            "{fqfn}"
        );
        // The key of a trigger or a schedule gives the same ID as the End records.
        assert_eq!(
            call.awaited_invocation_id(fingerprint()),
            recorded_by_callee(),
            "{fqfn}"
        );
        let failed = end(accepted(Err(SerializableRpcError::Denied {
            details: "denied".to_string(),
        })));
        assert_eq!(
            call.accepted_invocation_id(&failed).unwrap(),
            None,
            "{fqfn}"
        );
    }
}

#[test]
fn other_host_calls_are_not_agent_calls() {
    let mut other = start(GolemRpcWasmRpcInvokeAndAwaitResult::FQFN, invoke_request());
    other.function_name = "golem::rpc::wasm-rpc::upsert".to_string();
    assert_eq!(AgentCall::from_start(&other).unwrap(), None);
}
