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

use super::{ObservedOutput, await_outcome, cancel_outcome, recorded_output, status_outcome};
use crate::durable_host::concurrent::InMemoryOplog;
use crate::services::oplog::Oplog;
use crate::services::rpc::RpcError;
use crate::worker::tool_result_contracts::ToolResultContracts;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InvocationSessionResult, invocation_session_result,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    HandleToolSuccess, HandleToolValue, InvocationHandleSuccess, InvocationLifecycleState,
    invocation_handle_success,
};
use golem_common::model::OplogIndex;
use golem_common::model::ToolResultContractRef;
use golem_common::model::oplog::ToolResultContract;
use golem_common::model::oplog::payload::types::RecordedInvocationOutput;
use golem_common::model::oplog::types::{
    SerializableCustomToolError, SerializableInvocationStatus, SerializableToolError,
    SerializableToolInvocationResult, SerializableToolRpcError,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::{IntoTypedSchemaValue, TypedSchemaValue};
use golem_schema::proto::golem::common::Empty;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::BTreeMap;
use std::sync::Arc;
use test_r::test;

fn success(result: invocation_handle_success::Result) -> InvocationHandleSuccess {
    InvocationHandleSuccess {
        result: Some(result),
    }
}

fn status(state: InvocationLifecycleState) -> InvocationHandleSuccess {
    success(invocation_handle_success::Result::Status(state as i32))
}

fn output(result: invocation_session_result::Result) -> InvocationSessionResult {
    InvocationSessionResult {
        result: Some(result),
        ..Default::default()
    }
}

fn unestablished() -> WorkerExecutorError {
    WorkerExecutorError::runtime(
        "authority over the invocation could not be established; try again",
    )
}

#[test]
fn status_records_every_lifecycle_state_including_background_failure() {
    assert_eq!(
        status_outcome(Ok(status(InvocationLifecycleState::BackgroundFailed))).unwrap(),
        Ok(SerializableInvocationStatus::BackgroundFailed)
    );
    assert_eq!(
        status_outcome(Ok(status(InvocationLifecycleState::Scheduled))).unwrap(),
        Ok(SerializableInvocationStatus::Scheduled)
    );
    assert!(status_outcome(Ok(status(InvocationLifecycleState::Unspecified))).is_err());
}

#[test]
fn authorization_refusals_are_recorded_and_operational_failures_trap() {
    assert_eq!(
        status_outcome(Err(WorkerExecutorError::permission_denied(
            "not the starter"
        )))
        .unwrap(),
        Err(RpcError::Denied {
            details: "not the starter".to_string()
        })
    );
    assert!(status_outcome(Err(unestablished())).is_err());
    assert!(await_outcome(Err(unestablished())).is_err());
    assert!(cancel_outcome(Err(unestablished())).is_err());
    assert!(
        cancel_outcome(Err(WorkerExecutorError::AgentNotFound {
            agent_id: crate::test_agent_id("target")
        }))
        .is_err()
    );
}

#[test]
fn not_found_is_recorded_for_every_operation() {
    let not_found = || success(invocation_handle_success::Result::NotFound(Empty {}));
    assert!(matches!(
        status_outcome(Ok(not_found())).unwrap(),
        Err(RpcError::NotFound { .. })
    ));
    assert!(matches!(
        await_outcome(Ok(not_found())).unwrap(),
        Err(RpcError::NotFound { .. })
    ));
    assert!(matches!(
        cancel_outcome(Ok(not_found())).unwrap(),
        Err(RpcError::NotFound { .. })
    ));
}

#[test]
fn cancel_records_its_decision() {
    for decided in [false, true] {
        assert_eq!(
            cancel_outcome(Ok(success(invocation_handle_success::Result::Cancelled(
                decided
            ))))
            .unwrap(),
            Ok(decided)
        );
    }
}

#[test]
fn await_of_a_cancelled_invocation_records_cancelled() {
    let failure = success(invocation_handle_success::Result::InvocationFailure(
        WorkerExecutorError::InvocationCancelled.into(),
    ));
    assert!(matches!(
        await_outcome(Ok(failure)).unwrap(),
        Err(RpcError::Cancelled { .. })
    ));
}

#[test]
fn await_records_a_unit_result_and_refuses_streams() {
    assert_eq!(
        await_outcome(Ok(success(invocation_handle_success::Result::Output(
            output(invocation_session_result::Result::NoResult(Empty {}))
        ))))
        .unwrap(),
        Ok(ObservedOutput::Agent(SchemaValue::Tuple {
            elements: Vec::new()
        }))
    );
    let mut streaming = output(invocation_session_result::Result::NoResult(Empty {}));
    streaming.new_stream_mappings = vec![DurableStreamMapping::default()];
    assert!(matches!(
        await_outcome(Ok(success(invocation_handle_success::Result::Output(
            streaming
        ))))
        .unwrap(),
        Err(RpcError::ProtocolError { .. })
    ));
}

fn tool_success(value: Option<HandleToolValue>) -> InvocationHandleSuccess {
    success(invocation_handle_success::Result::ToolSuccess(
        HandleToolSuccess {
            invocation: Some(InvocationSessionResult::default()),
            value,
        },
    ))
}

/// The answer of a target that sends `value` with its contract.
fn sent_tool_value(value: &TypedSchemaValue) -> HandleToolValue {
    let (contract, digest) = ToolResultContract {
        result: Some(value.graph().clone()),
    }
    .encode()
    .unwrap();
    HandleToolValue {
        value: Some(value.value().clone().try_into().unwrap()),
        contract_digest: digest.to_vec(),
        contract: Some(contract),
    }
}

fn no_contracts() -> Arc<ToolResultContracts> {
    Arc::new(ToolResultContracts::seeded(&BTreeMap::new()))
}

#[test]
async fn await_records_a_tool_value_with_the_contract_that_it_was_sent() {
    let value = ("matched".to_string(), 73_u32)
        .into_typed_schema_value()
        .unwrap();
    let observed = await_outcome(Ok(tool_success(Some(sent_tool_value(&value)))))
        .unwrap()
        .unwrap();
    let (output, contract) = recorded_output(observed, &no_contracts()).await.unwrap();
    assert_eq!(
        output,
        RecordedInvocationOutput::Tool(Some(value.value().clone()))
    );
    assert!(contract.is_some());

    let observed = await_outcome(Ok(tool_success(None))).unwrap().unwrap();
    let (output, contract) = recorded_output(observed, &no_contracts()).await.unwrap();
    assert_eq!(output, RecordedInvocationOutput::Tool(None));
    assert!(contract.is_none());
}

#[test]
async fn await_refuses_a_tool_value_without_its_own_contract() {
    let sent = sent_tool_value(&"payload".to_string().into_typed_schema_value().unwrap());
    let other = sent_tool_value(&73_u32.into_typed_schema_value().unwrap());
    let (no_result, no_result_digest) = ToolResultContract { result: None }.encode().unwrap();
    for refused in [
        HandleToolValue {
            contract: None,
            ..sent.clone()
        },
        HandleToolValue {
            contract: other.contract,
            ..sent.clone()
        },
        HandleToolValue {
            contract_digest: vec![0; 31],
            ..sent.clone()
        },
        HandleToolValue {
            contract_digest: no_result_digest.to_vec(),
            contract: Some(no_result),
            ..sent
        },
    ] {
        let observed = await_outcome(Ok(tool_success(Some(refused.clone()))))
            .unwrap()
            .unwrap();
        assert!(
            recorded_output(observed, &no_contracts()).await.is_err(),
            "{refused:?}"
        );
    }
}

#[test]
async fn await_takes_a_left_out_contract_only_from_the_oplog_of_its_owner() {
    let value = "payload".to_string().into_typed_schema_value().unwrap();
    let left_out = HandleToolValue {
        contract: None,
        ..sent_tool_value(&value)
    };
    let digest: [u8; 32] = left_out.contract_digest.clone().try_into().unwrap();
    let observe = || {
        await_outcome(Ok(tool_success(Some(left_out.clone()))))
            .unwrap()
            .unwrap()
    };
    let known = OplogIndex::from_u64(7);
    let contracts = |digest| {
        let contract = ToolResultContractRef {
            digest,
            last_use: None,
        };
        Arc::new(ToolResultContracts::seeded(&BTreeMap::from([(
            known, contract,
        )])))
    };
    let (output, contract) = recorded_output(observe(), &contracts(digest))
        .await
        .unwrap();
    assert_eq!(
        output,
        RecordedInvocationOutput::Tool(Some(value.value().clone()))
    );
    let oplog: Arc<dyn Oplog> = Arc::new(InMemoryOplog::new());
    assert_eq!(contract.unwrap().record(&oplog).await.unwrap(), known);

    assert!(
        recorded_output(observe(), &contracts([0; 32]))
            .await
            .is_err()
    );
}

#[test]
fn await_refuses_a_streaming_tool_success() {
    let streaming = success(invocation_handle_success::Result::ToolSuccess(
        HandleToolSuccess {
            invocation: Some(InvocationSessionResult {
                new_stream_mappings: vec![DurableStreamMapping::default()],
                ..Default::default()
            }),
            value: None,
        },
    ));
    assert!(matches!(
        await_outcome(Ok(streaming)).unwrap(),
        Err(RpcError::ProtocolError { .. })
    ));
}

#[test]
fn await_preserves_declared_tool_errors() {
    use golem_common::model::oplog::PublicExternalToolResult;

    let failure = SerializableToolRpcError::RemoteToolError(Box::new(
        SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
            name: "missing-record".into(),
            payload: (31_u64, "unavailable".to_string())
                .into_typed_schema_value()
                .unwrap(),
        })),
    ));
    for expected in [failure, SerializableToolRpcError::Cancelled] {
        let public = PublicExternalToolResult::Failure(expected.clone());
        assert_eq!(
            await_outcome(Ok(success(invocation_handle_success::Result::Output(
                output(invocation_session_result::Result::ToolResult(
                    public.try_into().unwrap()
                )),
            ))))
            .unwrap()
            .unwrap_err(),
            RpcError::from(expected),
        );
    }
    let success_without_a_contract =
        PublicExternalToolResult::Success(SerializableToolInvocationResult { result: None });
    for malformed in [
        Default::default(),
        success_without_a_contract.try_into().unwrap(),
    ] {
        assert!(
            await_outcome(Ok(success(invocation_handle_success::Result::Output(
                output(invocation_session_result::Result::ToolResult(malformed)),
            ))))
            .is_err()
        );
    }
}

#[test]
fn a_result_of_another_operation_traps() {
    assert!(await_outcome(Ok(status(InvocationLifecycleState::Completed))).is_err());
    assert!(
        status_outcome(Ok(success(invocation_handle_success::Result::Cancelled(
            true
        ))))
        .is_err()
    );
    assert!(cancel_outcome(Ok(InvocationHandleSuccess { result: None })).is_err());
}
