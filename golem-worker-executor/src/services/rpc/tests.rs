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

use super::{RpcError, method_validation_revision, rpc_error_from_failure};
use crate::services::worker_proxy::WorkerProxyError;
use golem_api_grpc::proto::golem::worker::{InvocationFailure, InvocationFailureKind};
use golem_common::model::agent::{AgentError as ModelAgentError, InvocationFreshnessDisposition};
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::types::SerializableRpcError;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::cell::Cell;
use test_r::test;

#[derive(Default)]
pub(crate) struct HandleEnvironments;

#[async_trait::async_trait]
impl super::EnvironmentStateService for HandleEnvironments {
    async fn get_agent_deployment(
        &self,
        _: golem_common::model::environment::EnvironmentId,
        _: &golem_common::model::agent::AgentTypeName,
    ) -> Result<Option<golem_service_base::model::AgentDeploymentDetails>, WorkerExecutorError>
    {
        unreachable!()
    }

    async fn get_agent_secrets(
        &self,
        _: golem_common::model::environment::EnvironmentId,
    ) -> Result<
        std::collections::HashMap<
            golem_common::model::agent_secret::CanonicalAgentSecretPath,
            golem_service_base::model::agent_secret::AgentSecret,
        >,
        WorkerExecutorError,
    > {
        unreachable!()
    }

    async fn get_agent_secret_revision(
        &self,
        _: golem_common::model::environment::EnvironmentId,
        _: golem_common::model::agent_secret::AgentSecretOwner,
        _: golem_common::model::agent_secret::AgentSecretId,
        _: golem_common::model::agent_secret::CanonicalAgentSecretPath,
        _: golem_common::model::agent_secret::AgentSecretRevisionSelector,
        _: golem_common::model::agent_secret::AgentSecretReadMode,
    ) -> Result<Option<golem_service_base::model::agent_secret::AgentSecret>, WorkerExecutorError>
    {
        unreachable!()
    }

    async fn get_retry_policies(
        &self,
        _: golem_common::model::environment::EnvironmentId,
    ) -> Result<Vec<golem_common::model::retry_policy::NamedRetryPolicy>, WorkerExecutorError> {
        unreachable!()
    }
}

struct ToolHandleEnvironments {
    lookup: Result<
        Option<golem_common::model::type_id::TypeId>,
        crate::services::environment_state::ToolDiscoveryError,
    >,
}

#[async_trait::async_trait]
impl super::EnvironmentStateService for ToolHandleEnvironments {
    async fn get_agent_deployment(
        &self,
        environment: golem_common::model::environment::EnvironmentId,
        name: &golem_common::model::agent::AgentTypeName,
    ) -> Result<Option<golem_service_base::model::AgentDeploymentDetails>, WorkerExecutorError>
    {
        super::EnvironmentStateService::get_agent_deployment(&HandleEnvironments, environment, name)
            .await
    }

    async fn get_agent_secrets(
        &self,
        environment: golem_common::model::environment::EnvironmentId,
    ) -> Result<
        std::collections::HashMap<
            golem_common::model::agent_secret::CanonicalAgentSecretPath,
            golem_service_base::model::agent_secret::AgentSecret,
        >,
        WorkerExecutorError,
    > {
        super::EnvironmentStateService::get_agent_secrets(&HandleEnvironments, environment).await
    }

    async fn get_agent_secret_revision(
        &self,
        environment: golem_common::model::environment::EnvironmentId,
        owner: golem_common::model::agent_secret::AgentSecretOwner,
        id: golem_common::model::agent_secret::AgentSecretId,
        path: golem_common::model::agent_secret::CanonicalAgentSecretPath,
        revision: golem_common::model::agent_secret::AgentSecretRevisionSelector,
        mode: golem_common::model::agent_secret::AgentSecretReadMode,
    ) -> Result<Option<golem_service_base::model::agent_secret::AgentSecret>, WorkerExecutorError>
    {
        super::EnvironmentStateService::get_agent_secret_revision(
            &HandleEnvironments,
            environment,
            owner,
            id,
            path,
            revision,
            mode,
        )
        .await
    }

    async fn get_retry_policies(
        &self,
        environment: golem_common::model::environment::EnvironmentId,
    ) -> Result<Vec<golem_common::model::retry_policy::NamedRetryPolicy>, WorkerExecutorError> {
        super::EnvironmentStateService::get_retry_policies(&HandleEnvironments, environment).await
    }

    async fn resolve_tool_type_id(
        &self,
        _: golem_common::model::environment::EnvironmentId,
        _: &golem_common::model::tool::ToolName,
    ) -> Result<
        Option<golem_common::model::type_id::TypeId>,
        crate::services::environment_state::ToolDiscoveryError,
    > {
        self.lookup.clone()
    }
}

#[test]
async fn tool_handle_resolution_distinguishes_absence_from_operational_failure() {
    use crate::services::environment_state::ToolDiscoveryError;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::{InvocationId, InvocationOwner, OwnedInvocationId};
    use golem_service_base::clients::registry::RegistryServiceError;

    let invocation = OwnedInvocationId::new(
        InvocationOwner::Tool("report".parse().unwrap()),
        InvocationId::from(uuid::Uuid::from_u128(5)),
    );
    let environment = EnvironmentId(uuid::Uuid::from_u128(1));
    let absent = super::invocation_handle_owner(
        &invocation,
        environment,
        &ToolHandleEnvironments { lookup: Ok(None) },
    )
    .await
    .unwrap_err();
    assert_eq!(
        absent,
        WorkerExecutorError::permission_denied(
            "authority over the tool invocation could not be established"
        )
    );

    let unavailable = super::invocation_handle_owner(
        &invocation,
        environment,
        &ToolHandleEnvironments {
            lookup: Err(ToolDiscoveryError::Mcp(
                RegistryServiceError::internal_client_error("private MCP outage details"),
            )),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        unavailable,
        WorkerExecutorError::runtime(
            "authority over the invocation could not be established; try again"
        )
    );
    assert!(matches!(unavailable, WorkerExecutorError::Runtime { .. }));
}

#[test]
async fn known_fresh_method_validation_uses_selected_revision_without_metadata_probe() {
    let probed_existing_worker = Cell::new(false);
    let revision =
        method_validation_revision(InvocationFreshnessDisposition::KnownFresh, || async {
            probed_existing_worker.set(true);
            Ok(Some(ComponentRevision::INITIAL))
        })
        .await
        .unwrap();

    assert_eq!(revision, None);
    assert!(!probed_existing_worker.get());
}

#[test]
async fn may_exist_method_validation_uses_existing_worker_revision() {
    let probed_existing_worker = Cell::new(false);
    let existing_revision = ComponentRevision::new(7).unwrap();
    let revision = method_validation_revision(InvocationFreshnessDisposition::MayExist, || async {
        probed_existing_worker.set(true);
        Ok(Some(existing_revision))
    })
    .await
    .unwrap();

    assert_eq!(revision, Some(existing_revision));
    assert!(probed_existing_worker.get());
}

/// The deployed revision is selected only when the agent is known to be fresh or is found
/// to be absent. A lookup that fails must not select it: an existing agent pinned to a
/// revision with a different signature for the method would be validated against the wrong
/// one, and a storage outage would be reported as a protocol error.
#[test]
async fn may_exist_method_validation_propagates_a_failed_lookup() {
    let result = method_validation_revision(InvocationFreshnessDisposition::MayExist, || async {
        Err(WorkerExecutorError::runtime(
            "key-value storage unavailable",
        ))
    })
    .await;

    assert!(
        result.is_err(),
        "a failed lookup selected a revision: {result:?}"
    );
}

#[test]
fn typed_worker_failure_preserves_rpc_error_category() {
    let worker_error = WorkerExecutorError::invalid_request("bad invocation");
    let error = rpc_error_from_failure(InvocationFailure {
        kind: InvocationFailureKind::Execution as i32,
        code: "worker-execution".to_string(),
        message: worker_error.to_string(),
        worker_error: Some(worker_error.into()),
    });

    assert_eq!(
        error,
        RpcError::RemoteAgentError {
            error: Box::new(ModelAgentError::InvalidInput("bad invocation".to_string(),)),
        }
    );
}
#[test]
fn cancelled_callee_is_the_same_permanent_error_before_and_after_acceptance() {
    let expected = RpcError::Cancelled {
        details: "Invocation was cancelled".to_string(),
    };
    let finished = rpc_error_from_failure(InvocationFailure {
        kind: InvocationFailureKind::Execution as i32,
        code: "worker-execution".to_string(),
        message: WorkerExecutorError::InvocationCancelled.to_string(),
        worker_error: Some(WorkerExecutorError::InvocationCancelled.into()),
    });
    // A rejection whose reason alone would read as a transient internal error.
    let rejected = super::remote::rpc_error_from_rejection(
        golem_api_grpc::proto::golem::worker::InvocationRejected {
            reason: golem_api_grpc::proto::golem::worker::InvocationRejectionReason::Internal
                as i32,
            error: WorkerExecutorError::InvocationCancelled.to_string(),
            worker_error: Some(WorkerExecutorError::InvocationCancelled.into()),
            ..Default::default()
        },
    );

    assert_eq!(finished, expected);
    assert_eq!(rejected, expected);
}

/// A reentrant call is the `reentrant-call` error, whether the target refused it before acceptance
/// or ended it before it started; a full pending bound keeps the target's `Retry-After`, and
/// guests see it as a remote internal error. The rejection's reason alone would read as a transient internal error, so the carried
/// worker error decides.
#[test]
fn reentrant_call_and_a_full_pending_bound_keep_their_meaning_across_the_wire() {
    use golem_api_grpc::proto::golem::worker::{InvocationRejected, InvocationRejectionReason};

    let agent_id = golem_common::model::AgentId::from_parts(7, 3);
    let reentrant = WorkerExecutorError::reentrant_call(&agent_id);
    let reject = |error: &WorkerExecutorError| {
        super::remote::rpc_error_from_rejection(InvocationRejected {
            reason: InvocationRejectionReason::Internal as i32,
            error: error.to_string(),
            worker_error: Some(error.clone().into()),
            ..Default::default()
        })
    };
    let expected = RpcError::ReentrantCall {
        details: format!(
            "the call to agent {agent_id} would wait for an invocation it descends from"
        ),
    };

    let rejected = reject(&reentrant);
    let ended = rpc_error_from_failure(InvocationFailure {
        kind: InvocationFailureKind::Execution as i32,
        code: "worker-execution".to_string(),
        message: reentrant.to_string(),
        worker_error: Some(reentrant.clone().into()),
    });
    assert_eq!(rejected, expected);
    assert_eq!(ended, expected);

    let full = reject(&WorkerExecutorError::PendingBoundFull {
        agent_id,
        retry_after_seconds: 3,
    });
    assert!(
        matches!(&full, RpcError::PendingBoundFull { details, retry_after }
            if details.contains("too many pending invocations")
                && *retry_after == std::time::Duration::from_secs(3)),
        "{full:?}"
    );
    assert!(
        matches!(
            SerializableRpcError::from(full),
            SerializableRpcError::RemoteInternalError { .. }
        ),
        "a guest and a recorded result see a full pending bound as a remote internal error"
    );

    let lost = reject(&WorkerExecutorError::AwaitedRpcReservationLost { agent_id });
    assert!(
        matches!(&lost, RpcError::ReservationLost { .. }),
        "a lost reservation must stay distinct from an ambiguous internal error: {lost:?}"
    );
}

#[test]
fn invalid_remote_request_is_an_agent_input_error() {
    let error = RpcError::from(WorkerExecutorError::invalid_request("wrong argument shape"));

    assert_eq!(
        error,
        RpcError::RemoteAgentError {
            error: Box::new(ModelAgentError::InvalidInput(
                "wrong argument shape".to_string()
            )),
        }
    );
}

#[test]
fn proxied_bad_request_is_an_agent_input_error() {
    let error = RpcError::from(WorkerProxyError::BadRequest(vec![
        "wrong argument shape".to_string(),
    ]));

    assert_eq!(
        error,
        RpcError::RemoteAgentError {
            error: Box::new(ModelAgentError::InvalidInput(
                "wrong argument shape".to_string()
            )),
        }
    );
}

#[test]
fn remote_agent_error_survives_serializable_roundtrip() {
    let error = RpcError::RemoteAgentError {
        error: Box::new(ModelAgentError::InvalidMethod("missing".to_string())),
    };

    let serialized = SerializableRpcError::from(error.clone());
    assert_eq!(RpcError::from(serialized), error);
}

#[test]
fn tool_rpc_errors_convert_to_shared_errors_without_losing_payloads() {
    use golem_common::model::tool::{
        SerializableCustomToolError, SerializableToolError, SerializableToolRpcError,
    };
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};

    for (internal, expected) in [
        (
            SerializableToolRpcError::ProtocolError("protocol".into()),
            RpcError::ProtocolError {
                details: "protocol".into(),
            },
        ),
        (
            SerializableToolRpcError::Denied("denied".into()),
            RpcError::Denied {
                details: "denied".into(),
            },
        ),
        (
            SerializableToolRpcError::NotFound("missing".into()),
            RpcError::NotFound {
                details: "missing".into(),
            },
        ),
        (
            SerializableToolRpcError::RemoteInternalError("internal".into()),
            RpcError::RemoteInternalError {
                details: "internal".into(),
            },
        ),
        (
            SerializableToolRpcError::Cancelled,
            RpcError::Cancelled {
                details: "tool invocation was cancelled".into(),
            },
        ),
        (
            SerializableToolRpcError::ResourceExhausted("quota".into()),
            RpcError::ResourceExhausted {
                details: "quota".into(),
            },
        ),
    ] {
        let shared = RpcError::from(internal);
        assert_eq!(shared, expected);
        assert_eq!(RpcError::from(SerializableRpcError::from(shared)), expected);
    }

    for error in [
        SerializableToolError::InvalidToolName("missing".into()),
        SerializableToolError::InvalidCommandPath(vec!["a".into(), "b".into()]),
        SerializableToolError::InvalidInput("input".into()),
        SerializableToolError::ConstraintViolation("constraint".into()),
        SerializableToolError::InvalidResult("result".into()),
        SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
            name: "secret-error".into(),
            payload: TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::secret(Default::default())),
                SchemaValue::Secret(golem_common::schema::schema_value::SecretValuePayload {
                    secret_id: uuid::Uuid::from_u128(71),
                    environment_id: uuid::Uuid::from_u128(29).into(),
                    owner: golem_common::schema::schema_value::SecretOwner::Environment,
                    config_key: Some(vec!["credential".into()]),
                    resolved_at: jiff::Timestamp::UNIX_EPOCH,
                    category: None,
                }),
            ),
        })),
    ] {
        let expected = RpcError::RemoteToolError {
            error: Box::new(error.clone()),
        };
        let shared = RpcError::from(SerializableToolRpcError::RemoteToolError(Box::new(error)));
        assert_eq!(shared, expected);
        assert_eq!(RpcError::from(SerializableRpcError::from(shared)), expected);
    }
}

#[test]
fn a_remote_schedule_names_the_scheduling_agent_as_parent_also_for_a_tool() {
    use super::remote::scheduled_invocation_start;
    use golem_common::model::caller::{Caller, Principal, ToolPrincipal};
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::tool::ToolName;
    use golem_common::model::{
        AgentFingerprint, AgentId, AgentInvocation, InvocationRequestKey, OwnedAgentId,
    };
    use golem_service_base::model::auth::AuthCtx;

    let environment_id = EnvironmentId(uuid::Uuid::from_u128(0xe0));
    let scheduler = AgentId::from_parts(7, 0xc0);
    let target = OwnedAgentId::new(environment_id, &AgentId::from_parts(8, 0xc1));
    let tool = Principal::Tool(ToolPrincipal {
        issuer: crate::test_callers::TEST_ISSUER.to_string(),
        environment_id,
        tool_name: ToolName::try_from("report").unwrap(),
    });
    for (case, immediate) in [
        ("the agent", crate::test_callers::agent_principal(scheduler)),
        ("a tool that the agent hosts", tool),
    ] {
        let (start, _) = scheduled_invocation_start(
            &target,
            AgentFingerprint(uuid::Uuid::from_u128(0xf1)),
            InvocationRequestKey::Unkeyed(uuid::Uuid::from_u128(0x5e)),
            AgentInvocation::AgentMethod {
                ancestors: Default::default(),
                idempotency_key: golem_common::model::InvocationId::from(uuid::Uuid::from_u128(1)),
                method_name: "increment".to_string(),
                input: golem_common::schema::SchemaValue::Tuple {
                    elements: Vec::new(),
                }
                .try_into()
                .unwrap(),
                allow_streams: false,
                invocation_context: InvocationContextStack::fresh(),
                parent_invocation: None,
                caller: Caller {
                    original: crate::test_callers::user_principal(),
                    immediate,
                    tokens: Vec::new(),
                },
                scope_card: None,
                authority: None,
            },
            jiff::Timestamp::now(),
            &scheduler,
            &AuthCtx::System,
        )
        .unwrap();
        assert_eq!(
            start.context.unwrap().parent,
            Some(scheduler.into()),
            "{case}"
        );
    }
}
