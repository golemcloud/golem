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

use self::standalone_fixture::{
    ARCHIVE_LAST_INDEX, BaselineToolDeployment, EXTENDED_FAILURE_RETENTION, FAILURE_LOOKUP_TIMEOUT,
    INITIAL_FAILURE_RETENTION, InvocationIdInput, REJECTED_OPERATION_CUT, StandaloneFixture,
    StandaloneSetup, ToolModeInput, ToolValueInput, wait_for_retention_deletion,
};
use crate::Tracing;
use crate::execution_observations::WorkerObservations;
use crate::scheduled_ephemeral::PausedScheduler;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use futures::StreamExt;
use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId as ProtoShardId};
use golem_api_grpc::proto::golem::worker::AgentInvocationMode as ProtoInvocationMode;
use golem_api_grpc::proto::golem::worker::InvocationRejectionReason;
use golem_api_grpc::proto::golem::worker::invocation_session_result;
use golem_api_grpc::proto::golem::worker::{
    InputStreamItem, InvocationRequest, ResumeAttach, ResumeOperation, StreamCursor,
    StreamDirection, StreamEnd, StreamTerminalAuthor, ToolByteStreamRole, input_stream_item,
    invocation_request, invocation_response, invocation_session_completion,
};
use golem_api_grpc::proto::golem::worker::{InvocationSessionResult, InvocationStart};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    AssignShardsRequest, InvocationLifecycleState, InvocationSummary, assign_shards_response,
};
use golem_common::agent_key;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::extraction::extract_component_metadata;
use golem_common::model::agent::{AgentMode, AgentTypeName, OwnerKind};
use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::application::ApplicationId;
use golem_common::model::caller::Caller;
use golem_common::model::component::{ComponentName, ComponentRevision};
use golem_common::model::component_metadata::ComponentProvisionConfig;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::durable_stream::{
    SessionFailure, StreamError, StreamSessionRecord, StreamTerminal,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::mcp_import::{McpImport, McpImportSource};
use golem_common::model::oplog::PublicExternalToolResult;
use golem_common::model::oplog::payload::types::{
    PublicToolOperationTerminal, SerializableEntityBodyExecution, SerializableToolError,
    SerializableToolRpcError,
};
use golem_common::model::oplog::{
    OplogEntry, OplogIndex, PublicAgentEntityKind, PublicAgentInvocation, PublicOplogEntry,
    PublicOplogEntryAttribution, PublicOplogEntryWithIndex,
};
use golem_common::model::tool::{
    ConfigKeyScope, SecretKeyScope, ToolBindingInput, ToolBindingOwner, ToolDeploymentState,
    ToolFilesystemAccess, ToolName, ToolProvisionConfig, ToolSource,
};
use golem_common::model::tool_middleware::{
    RegisteredToolMiddleware, ToolMiddlewareInstallation, ToolMiddlewareName, ToolMiddlewareSource,
};
use golem_common::model::{AgentFingerprint, InvocationId};
use golem_common::model::{InvocationOwner, InvocationRequestKey, OwnedInvocationId};
use golem_common::model::{ScheduleId, ScheduledAction, ShardAssignment, ShardId};
use golem_common::schema::IntoTypedSchemaValue;
use golem_common::schema::tool::argv::{self, ParsedToolArguments};
use golem_common::schema::tool::{OptionShape, ToolMiddleware, ToolMiddlewareScope};
use golem_common::schema::{
    BinaryRestrictions, BinaryValuePayload, FromSchema, SchemaGraph, SchemaType, SchemaValue,
    TypedSchemaValue, VariantValuePayload, build_input_record,
};
use golem_common::serialization::serialize;
use golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache;
use golem_common::{
    data_value,
    model::{AgentInvocationResult, AgentStatus, IdempotencyKey, OwnedAgentId, PromiseId},
};
use golem_mcp_import::tool::{Limits, ProjectedTool};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component as ComponentMetadata;
use golem_service_base::model::mcp_import::McpImportObservation;
use golem_test_framework::dsl::{CALL_TIMEOUT, SETTLE_TIMEOUT, TestDsl, spin_until, within};
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor::durable_host::tool::{
    ToolAttachmentModeMetadata, ToolBodyAdmissionMetadata, ToolOperationMetadata,
    ToolOperationWinnerMetadata, ToolOwnerFailureMetadata,
};
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor::services::environment_state::EnvironmentStateService;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::id_target;
use golem_worker_executor_test_utils::standalone_tool::StandaloneToolCall;
use golem_worker_executor_test_utils::{
    AgentInvocationSuccessGateHandle, CrashCheckpoint, CrashCheckpointServer, InvocationError,
    InvocationErrorExt, LastUniqueId, PrecompiledComponent, PromiseCheckpoint,
    PromiseCheckpointServer, ReplayAdmissionStage, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, ToolDeployment, WorkerExecutorTestDependencies,
    native_streaming_tool_metadata, native_test_tool_metadata, start_with_overrides,
    take_agent_oplog_over_at_epoch,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use support::{
    CliToolEvidence, MoonBitDualOutputEvidence, NativeOrderHttpServer,
    ReorderedToolActivationService, assert_tool_error, filesystem_cursor_none,
    filesystem_optional_line, filesystem_tool_input, invoke_cli_tool, invoke_filesystem_tool,
    invoke_filesystem_tool_success, native_deployment_state, rust_provider_deployment,
    start_native_order_http_server, wait_for_promise_checkpoint_to_await,
};
use test_r::{inherit_test_dep, timeout};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use wasmtime::Engine;
use wasmtime::component::Component;

mod attachment_cost_contract;
mod builtin_tools_and_generated_clients;
mod busy_period_tools;
mod caller_chains;
mod completed_reconstruction;
mod dropped_waits;
mod durable_entity_blob;
mod effect_stream_middleware;
mod env_overlay;
mod external_tool_stdio;
mod file_locks;
mod generated_client_matrix;
mod generated_client_resources;
mod git_clocks_and_web_fetch;
mod held_http_crash_recovery;
mod host_primary;
mod hosted_owner_replay;
mod live_cancellation_open_calls;
mod middleware_and_native;
mod middleware_approval;
mod middleware_audit;
mod middleware_fanout;
mod middleware_output_and_native;
mod middleware_rate_limit;
mod middleware_reconstruction;
mod middleware_secret_policy;
mod moonbit_sdk_tool_clients;
mod moonbit_tool_guest_exports;
mod native_config_policy;
mod node_tool_processes;
mod path_policy_acceptance;
mod python_sidecar;
mod rdbms_drop;
mod retention_storage;
mod rust_sdk_tool_clients;
mod schedule;
mod sdk_child_process_tools;
mod single_store_probe;
mod snapshot_attachments;
mod standalone_and_ephemeral_owners;
pub mod standalone_fixture;
mod standalone_middleware;
pub(crate) mod support;
mod tool_observer_replay;
mod tool_observer_trap;
mod tool_result_delivery;
mod trapped_leaf_observers;
mod traps_and_stdin_reconstruction;
mod trigger;
mod trigger_remote;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);

inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("rate_limit_middleware")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("filesystem_tools")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("audit_middleware")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("javascript_tools")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("typescript_tools")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("python")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("bash")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("git_tool")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("git_network_probe")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("web_fetch")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_ts_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_ts_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_moonbit_lifecycle_gol40")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_effect_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_effect_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_go_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_go_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("large_dynamic_memory")]
    PrecompiledComponent
);
