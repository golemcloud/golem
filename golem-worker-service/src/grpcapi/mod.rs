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

mod error;
pub(crate) mod worker;

use crate::bootstrap::Services;
use crate::config::GrpcApiConfig;
use crate::grpcapi::worker::WorkerGrpcApi;
use futures::TryFutureExt;
use golem_api_grpc::proto;
use golem_api_grpc::proto::golem::common::{ErrorBody, ErrorsBody};
use golem_api_grpc::proto::golem::worker::v1::worker_service_server::WorkerServiceServer;
use golem_api_grpc::proto::golem::worker::v1::{
    AgentError, WorkerExecutionError, agent_error, worker_execution_error,
};
use golem_common::base_model::api;
use golem_common::model::AgentId;
use golem_common::model::component::CanonicalFilePath;
use golem_service_base::net::bind_tcp_listener;
use golem_service_base::tls::server::GrpcServerTls;
use std::net::SocketAddr;
use tokio::task::JoinSet;
use tonic::Status;
use tonic::codec::CompressionEncoding;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic_tracing_opentelemetry::middleware;
use tonic_tracing_opentelemetry::middleware::filters;
use tracing::Instrument;

pub async fn start_grpc_server(
    addr: SocketAddr,
    config: &GrpcApiConfig,
    services: Services,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> anyhow::Result<u16> {
    let (health_reporter, health_service) = tonic_health::server::health_reporter();

    let listener = bind_tcp_listener(addr)?;

    let port = listener.local_addr()?.port();

    health_reporter
        .set_serving::<WorkerServiceServer<WorkerGrpcApi>>()
        .await;

    let reflection_service = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(proto::FILE_DESCRIPTOR_SET)
        .build_v1()
        .unwrap();

    join_set.spawn({
        let tls = GrpcServerTls::from_config(&config.tls, "grpc server")?;
        let server = Server::builder();

        server
            .layer(middleware::server::OtelGrpcLayer::default().filter(filters::reject_healthcheck))
            .add_service(reflection_service)
            .add_service(health_service)
            .add_service(
                WorkerServiceServer::new(WorkerGrpcApi::new(services.worker_service.clone()))
                    .send_compressed(CompressionEncoding::Gzip)
                    .accept_compressed(CompressionEncoding::Gzip)
                    .max_decoding_message_size(config.max_message_size)
                    .max_encoding_message_size(config.max_message_size),
            )
            // Custom incoming streams bypass Server's TCP_NODELAY default.
            .serve_with_incoming(GrpcServerTls::incoming(
                tls.as_ref(),
                TcpIncoming::from(listener).with_nodelay(Some(true)),
            ))
            .map_err(anyhow::Error::from)
            .in_current_span()
    });

    Ok(port)
}

pub fn validate_protobuf_agent_id(
    agent_id: Option<golem_api_grpc::proto::golem::worker::AgentId>,
) -> Result<AgentId, AgentError> {
    let agent_id = agent_id.ok_or_else(|| bad_request_error("Missing worker id"))?;
    agent_id
        .try_into()
        .map_err(|e| bad_request_error(format!("Invalid worker id: {e}")))
}

pub fn validate_protobuf_environment_id(
    environment_id: Option<golem_api_grpc::proto::golem::common::EnvironmentId>,
) -> Result<golem_common::model::environment::EnvironmentId, AgentError> {
    environment_id
        .ok_or_else(|| bad_request_error("Missing environment_id"))?
        .try_into()
        .map_err(|e| bad_request_error(format!("Invalid environment_id: {e}")))
}

/// The agent a request names by its agent ID and environment.
pub fn validate_protobuf_owned_agent_id(
    agent_id: Option<golem_api_grpc::proto::golem::worker::AgentId>,
    environment_id: Option<golem_api_grpc::proto::golem::common::EnvironmentId>,
) -> Result<golem_common::model::OwnedAgentId, AgentError> {
    let agent_id = validate_protobuf_agent_id(agent_id)?;
    let environment_id = validate_protobuf_environment_id(environment_id)?;
    Ok(golem_common::model::OwnedAgentId::new(
        environment_id,
        &agent_id,
    ))
}

pub fn validate_component_file_path(file_path: String) -> Result<CanonicalFilePath, AgentError> {
    CanonicalFilePath::from_abs_str(&file_path).map_err(|_| {
        bad_request_error_with_code(
            api::error_code::INVALID_COMPONENT_FILE_PATH,
            "Invalid file path",
        )
    })
}

pub fn bad_request_error<T>(error: T) -> AgentError
where
    T: Into<String>,
{
    bad_request_error_with_code(api::error_code::VALIDATION_ERROR, error)
}

pub fn bad_request_error_with_code<T>(code: &str, error: T) -> AgentError
where
    T: Into<String>,
{
    AgentError {
        error: Some(agent_error::Error::BadRequest(ErrorsBody {
            errors: vec![error.into()],
            code: code.to_string(),
        })),
    }
}

pub fn bad_request_errors(errors: Vec<String>) -> AgentError {
    bad_request_errors_with_code(api::error_code::VALIDATION_ERROR, errors)
}

pub fn bad_request_errors_with_code(code: &str, errors: Vec<String>) -> AgentError {
    AgentError {
        error: Some(agent_error::Error::BadRequest(ErrorsBody {
            errors,
            code: code.to_string(),
        })),
    }
}

pub fn error_to_status(error: AgentError) -> Status {
    match error.error {
        Some(agent_error::Error::BadRequest(ErrorsBody { errors, .. })) => {
            Status::invalid_argument(format!("Bad Request: {errors:?}"))
        }
        Some(agent_error::Error::Unauthorized(ErrorBody { error, .. })) => {
            Status::unauthenticated(error)
        }
        Some(agent_error::Error::LimitExceeded(ErrorBody { error, .. })) => {
            Status::resource_exhausted(error)
        }
        Some(agent_error::Error::NotFound(ErrorBody { error, .. })) => Status::not_found(error),
        Some(agent_error::Error::AlreadyExists(ErrorBody { error, .. })) => {
            Status::already_exists(error)
        }
        Some(agent_error::Error::InternalError(WorkerExecutionError { error: None })) => {
            Status::unknown("Unknown error")
        }

        Some(agent_error::Error::InternalError(WorkerExecutionError {
            error: Some(worker_execution_error),
        })) => {
            let pending_bound_full = matches!(
                worker_execution_error,
                worker_execution_error::Error::PendingBoundFull(_)
            );
            let message = match worker_execution_error {
                worker_execution_error::Error::InvalidRequest(err) => {
                    format!("Invalid Request: {}", err.details)
                }
                worker_execution_error::Error::NotAnAgent(err) => {
                    format!("Not An Agent: Agent ID = {:?}", err.agent_id)
                }
                worker_execution_error::Error::AgentAlreadyExists(err) => {
                    format!("Worker Already Exists: Worker ID = {:?}", err.agent_id)
                }
                worker_execution_error::Error::AgentKeyCollision(err) => {
                    format!(
                        "Agent Key Collision: Agent ID = {:?}, Requested Key = {}",
                        err.agent_id, err.requested_key
                    )
                }
                worker_execution_error::Error::CreateIdempotencyKeyConflict(err) => {
                    format!(
                        "Create Idempotency Key Conflict: Agent ID = {:?}",
                        err.agent_id
                    )
                }
                worker_execution_error::Error::AgentCreationFailed(err) => format!(
                    "Worker Creation Failed: Worker ID = {:?}, Details: {}",
                    err.agent_id, err.details
                ),
                worker_execution_error::Error::FailedToResumeAgent(err) => {
                    format!("Failed To Resume Worker: Worker ID = {:?}", err.agent_id)
                }
                worker_execution_error::Error::ComponentNotFound(err) => {
                    format!("Component for id {:?} not found", err.component_id)
                }
                worker_execution_error::Error::ComponentDownloadFailed(err) => format!(
                    "Component Download Failed: Component ID = {:?}, Version: {}, Reason: {}",
                    err.component_id, err.component_revision, err.reason
                ),
                worker_execution_error::Error::ComponentServiceUnavailable(err) => format!(
                    "Component Service Unavailable: Component ID = {:?}, Version: {:?}, Reason: {}",
                    err.component_id, err.component_revision, err.reason
                ),
                worker_execution_error::Error::ComponentServiceRefused(err) => format!(
                    "Component Service Refused: Component ID = {:?}, Version: {:?}, Kind: {:?}, Reason: {}",
                    err.component_id,
                    err.component_revision,
                    err.kind(),
                    err.reason
                ),
                worker_execution_error::Error::ComponentParseFailed(err) => format!(
                    "Component Parsing Failed: Component ID = {:?}, Version: {}, Reason: {}",
                    err.component_id, err.component_revision, err.reason
                ),
                worker_execution_error::Error::GetCurrentVersionOfComponentFailed(err) => format!(
                    "Get Current Version Of Component Failed: Component ID = {:?}, Reason: {}",
                    err.component_id, err.reason
                ),
                worker_execution_error::Error::PromiseNotFound(err) => {
                    format!("Promise Not Found: Promise ID = {:?}", err.promise_id)
                }
                worker_execution_error::Error::PromiseDropped(err) => {
                    format!("Promise Dropped: Promise ID = {:?}", err.promise_id)
                }
                worker_execution_error::Error::PromiseAlreadyCompleted(err) => format!(
                    "Promise Already Completed: Promise ID = {:?}",
                    err.promise_id
                ),
                worker_execution_error::Error::Interrupted(err) => format!(
                    "Interrupted: Recover Immediately = {}",
                    err.recover_immediately
                ),
                worker_execution_error::Error::ParamTypeMismatch(_) => {
                    "Parameter Type Mismatch".to_string()
                }
                worker_execution_error::Error::NoValueInMessage(_) => {
                    "No Value In Message".to_string()
                }
                worker_execution_error::Error::ValueMismatch(err) => {
                    format!("Value Mismatch: {}", err.details)
                }
                worker_execution_error::Error::UnexpectedOplogEntry(err) => {
                    match err
                        .divergence
                        .map(golem_common::model::oplog::ReplayDivergence::try_from)
                    {
                        Some(Ok(divergence)) => divergence.to_string(),
                        Some(Err(error)) => format!("Unexpected oplog entry: {error}"),
                        None => "Unexpected oplog entry".to_string(),
                    }
                }
                worker_execution_error::Error::RuntimeError(err) => {
                    format!("Runtime Error: {}", err.details)
                }
                worker_execution_error::Error::InvalidShardId(err) => format!(
                    "Invalid Shard ID: Shard ID = {:?}, Shard IDs: {:?}",
                    err.shard_id, err.shard_ids
                ),
                worker_execution_error::Error::PreviousInvocationFailed(_) => {
                    "Previous Invocation Failed".to_string()
                }
                worker_execution_error::Error::PreviousInvocationExited(_) => {
                    "Previous Invocation Exited".to_string()
                }
                worker_execution_error::Error::Unknown(err) => {
                    format!("Unknown Error: {}", err.details)
                }
                worker_execution_error::Error::InvalidAccount(_) => "Invalid Account".to_string(),
                worker_execution_error::Error::AgentNotFound(err) => {
                    format!("Worker Not Found: Worker ID = {:?}", err.agent_id)
                }
                worker_execution_error::Error::ShardingNotReady(_) => {
                    "Sharding Not Ready".to_string()
                }
                worker_execution_error::Error::InvocationCancelled(_) => {
                    "Invocation Cancelled".to_string()
                }
                worker_execution_error::Error::FileSystemError(_) => {
                    "Failed accessing worker filesystem".to_string()
                }
                worker_execution_error::Error::InvocationFailed(_) => {
                    "Invocation Failed".to_string()
                }
                worker_execution_error::Error::PermissionDenied(err) => {
                    format!("Permission Denied: {}", err.details)
                }
                worker_execution_error::Error::AgentNeverLive(err) => {
                    format!("Agent Never Live: Worker ID = {:?}", err.agent_id)
                }
                worker_execution_error::Error::NeverLiveEffectRefused(err) => {
                    format!("Never-Live Effect Refused: Boundary = {}", err.boundary)
                }
                worker_execution_error::Error::DeploymentRevisionMismatch(err) => format!(
                    "Deployment Revision Mismatch: Expected = {}, Actual = {}",
                    err.expected, err.actual
                ),
                worker_execution_error::Error::ToolProvisionsFiles(err) => {
                    format!("Tool Provisions Files: Tool = {}", err.tool_name)
                }
                worker_execution_error::Error::OplogExpired(err) => format!(
                    "Oplog Expired: Worker ID = {:?}, Retained Start = {}",
                    err.agent_id, err.retained_start
                ),
                worker_execution_error::Error::PendingBoundFull(err) => format!(
                    "Pending Bound Full: Agent ID = {:?}, Retry After = {}s",
                    err.agent_id, err.retry_after_seconds
                ),
                worker_execution_error::Error::AwaitedRpcReservationLost(err) => format!(
                    "Awaited RPC Reservation Lost: Agent ID = {:?}",
                    err.agent_id
                ),
                worker_execution_error::Error::ReentrantCall(err) => {
                    format!("Reentrant Call: {}", err.details)
                }
                worker_execution_error::Error::StaleCursor(err) => format!(
                    "Stale Oplog Cursor: Worker ID = {:?}, Next Index = {}, Reason = {:?}",
                    err.agent_id, err.next_oplog_index, err.reason
                ),
            };
            if pending_bound_full {
                Status::resource_exhausted(message)
            } else {
                Status::internal(message)
            }
        }
        None => Status::unknown("Unknown error"),
    }
}

pub fn parse_json_invoke_parameters(
    parameters: &[String],
) -> Result<Vec<serde_json::Value>, AgentError> {
    let optionally_typed_parameters: Vec<serde_json::Value> = parameters
        .iter()
        .map(|param| serde_json::from_str(param))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| bad_request_error(format!("Failed to parse JSON parameters: {err:?}")))?;

    Ok(optionally_typed_parameters)
}
