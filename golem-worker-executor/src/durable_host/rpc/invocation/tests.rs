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

use super::{
    ObservedOutput, ToolResultDecoderEntry, await_outcome, cancel_outcome, status_outcome,
    typed_output,
};
use crate::services::rpc::RpcError;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InvocationSessionResult, invocation_session_result,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    HandleToolSuccess, HandleToolValue, InvocationHandleSuccess, InvocationLifecycleState,
    invocation_handle_success,
};
use golem_common::model::oplog::ToolResultContract;
use golem_common::model::oplog::payload::types::SerializableInvocationOutput;
use golem_common::model::oplog::types::{
    SerializableCustomToolError, SerializableInvocationStatus, SerializableToolError,
    SerializableToolInvocationResult, SerializableToolRpcError,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::{IntoTypedSchemaValue, TypedSchemaValue};
use golem_schema::proto::golem::common::Empty;
use golem_service_base::error::worker_executor::WorkerExecutorError;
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

#[test]
async fn await_restores_tool_result_schemas_from_the_sent_contract() {
    let value = ("matched".to_string(), 73_u32)
        .into_typed_schema_value()
        .unwrap();
    let sent = sent_tool_value(&value);
    let observed = await_outcome(Ok(tool_success(Some(sent.clone()))))
        .unwrap()
        .unwrap();
    let (output, contract) = typed_output(observed, None).await.unwrap();
    assert_eq!(
        output,
        SerializableInvocationOutput::Tool(SerializableToolInvocationResult {
            result: Some(Box::new(value)),
        })
    );
    assert_eq!(contract.unwrap().digest().to_vec(), sent.contract_digest);

    let observed = await_outcome(Ok(tool_success(None))).unwrap().unwrap();
    let (output, contract) = typed_output(observed, None).await.unwrap();
    assert_eq!(
        output,
        SerializableInvocationOutput::Tool(SerializableToolInvocationResult { result: None })
    );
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
        assert!(typed_output(observed, None).await.is_err(), "{refused:?}");
    }
}

#[test]
async fn await_takes_a_left_out_contract_only_from_the_one_it_named() {
    let value = "payload".to_string().into_typed_schema_value().unwrap();
    let sent = sent_tool_value(&value);
    let observe = |sent: HandleToolValue| {
        await_outcome(Ok(tool_success(Some(sent))))
            .unwrap()
            .unwrap()
    };
    let (expected, contract) = typed_output(observe(sent.clone()), None).await.unwrap();
    let left_out = HandleToolValue {
        contract: None,
        ..sent
    };
    let (output, _) = typed_output(observe(left_out.clone()), contract.clone())
        .await
        .unwrap();
    assert_eq!(output, expected);

    let other_value = 73_u32.into_typed_schema_value().unwrap();
    let other = sent_tool_value(&other_value);
    let (output, replaced) = typed_output(observe(other.clone()), contract.clone())
        .await
        .unwrap();
    assert_eq!(
        output,
        SerializableInvocationOutput::Tool(SerializableToolInvocationResult {
            result: Some(Box::new(other_value)),
        }),
        "a sent contract replaces the named one"
    );
    assert_eq!(replaced.unwrap().digest().to_vec(), other.contract_digest);

    let other = HandleToolValue {
        contract: None,
        value: left_out.value,
        ..other
    };
    assert!(typed_output(observe(other), contract).await.is_err());
}

#[test]
fn a_result_decoder_accepts_only_the_schema_that_its_client_expects() {
    use golem_common::schema::{MetadataEnvelope, NamedFieldType, SchemaGraph, SchemaType};

    let route = |fields: [&str; 2], doc: Option<&str>| {
        SchemaGraph::anonymous(SchemaType::record(
            fields
                .into_iter()
                .map(|name| NamedFieldType {
                    name: name.to_string(),
                    body: SchemaType::string(),
                    metadata: MetadataEnvelope {
                        doc: doc.map(str::to_string),
                        ..Default::default()
                    },
                })
                .collect(),
        ))
    };
    let decoder = |expected| ToolResultDecoderEntry {
        expected: std::sync::Arc::new(expected),
        known_contract: Default::default(),
    };
    let result = |schema, value| {
        SerializableInvocationOutput::Tool(SerializableToolInvocationResult {
            result: Some(Box::new(TypedSchemaValue::new(schema, value))),
        })
    };
    let cities = || SchemaValue::Record {
        fields: vec![
            SchemaValue::String("Oslo".into()),
            SchemaValue::String("Bergen".into()),
        ],
    };
    let unit = || SchemaValue::Tuple {
        elements: Vec::new(),
    };
    let unit_schema = || SchemaGraph::anonymous(SchemaType::tuple(vec![]));
    let no_result =
        SerializableInvocationOutput::Tool(SerializableToolInvocationResult { result: None });

    let expects_route = decoder(Some(route(["source", "destination"], None)));
    let accepted = result(route(["source", "destination"], Some("A city")), cities());
    assert_eq!(expects_route.accepts(&accepted), Ok(()));
    for refused in [
        result(route(["destination", "source"], None), cities()),
        SerializableInvocationOutput::Agent(cities()),
        no_result.clone(),
    ] {
        assert!(expects_route.accepts(&refused).is_err(), "{refused:?}");
    }

    let expects_unit = decoder(Some(unit_schema()));
    assert_eq!(expects_unit.accepts(&result(unit_schema(), unit())), Ok(()));
    assert!(expects_unit.accepts(&no_result).is_err());

    let expects_no_result = decoder(None);
    assert_eq!(expects_no_result.accepts(&no_result), Ok(()));
    assert!(
        expects_no_result
            .accepts(&result(unit_schema(), unit()))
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
