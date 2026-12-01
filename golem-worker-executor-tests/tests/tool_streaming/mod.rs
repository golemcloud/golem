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
    ARCHIVE_LAST_INDEX, BaselineToolDeployment, CHECKPOINT_TIMEOUT, EXTENDED_FAILURE_RETENTION,
    FAILURE_LOOKUP_TIMEOUT, INITIAL_FAILURE_RETENTION, InvocationIdInput, REJECTED_OPERATION_CUT,
    StandaloneFixture, StandaloneSetup, ToolModeInput, ToolValueInput, wait_for_retention_deletion,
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
use golem_common::model::component::{ComponentId, ComponentName, ComponentRevision};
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
    model::{
        AgentInvocationResult, AgentStatus, IdempotencyKey, OwnedAgentId, PromiseId, RetryConfig,
    },
};
use golem_mcp_import::tool::{Limits, ProjectedTool};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component as ComponentMetadata;
use golem_service_base::model::mcp_import::McpImportObservation;
use golem_test_framework::dsl::{CALL_TIMEOUT, SETTLE_TIMEOUT, TestDsl, spin_until, within};
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor::durable_host::tool::{
    ToolAttachmentModeMetadata, ToolBodyAdmissionMetadata, ToolOperationLaneMetadata,
    ToolOperationMetadata, ToolOperationWinnerMetadata, ToolOwnerFailureMetadata,
};
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor::services::environment_state::EnvironmentStateService;
use golem_worker_executor::worker::owner_lane::OwnerInvocationId;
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
    filesystem_optional_line, filesystem_tool_input, incomplete_starts_before, invoke_cli_tool,
    invoke_filesystem_tool, invoke_filesystem_tool_success, native_deployment_state,
    rust_provider_deployment, start_native_order_http_server, start_with_agent_sockets,
    wait_for_promise_checkpoint_to_await,
};
use test_r::{inherit_test_dep, test, timeout};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use wasmtime::Engine;
use wasmtime::component::Component;

mod attachment_cost_contract;
mod builtin_tools_and_generated_clients;
mod caller_chains;
mod chunk_f_policy_acceptance;
mod chunk_m_stream_deltas;
mod completed_reconstruction;
mod dropped_waits;
mod durable_entity_blob;
mod git_clocks_and_web_fetch;
mod gol40_k1_audit_acceptance;
mod held_http_crash_recovery;
mod live_cancellation_open_calls;
mod matrix_client_resource_acceptance;
mod matrix_conformance;
mod middleware_acceptance;
mod middleware_and_native;
mod moonbit_exports;
mod moonbit_sdk_rows_acceptance;
mod node_tool_processes;
mod path_policy_acceptance;
mod python_sidecar;
mod rdbms_drop;
mod retention_storage;
mod rust_sdk_gol40_conformance;
mod sdk_child_process_tools;
mod single_store_probe;
mod snapshot_attachments;
mod standalone_fixture;
mod standalone_middleware;
pub(crate) mod support;
mod tool_result_delivery;
mod trapped_leaf_observers;
mod traps_and_stdin_reconstruction;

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

fn optional_u32(value: Option<u32>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::u32()),
        SchemaValue::Option {
            inner: value.map(|value| Box::new(SchemaValue::U32(value))),
        },
    )
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn native_external_tool_scalar_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let NativeOrderHttpServer {
        port: native_order_port,
        server: _native_order_server,
        effects: native_order_requests,
    } = start_native_order_http_server(None).await;
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_path = deps
        .component_directory
        .join(format!("{}.wasm", provider.wasm_name));
    let metadata = extract_component_metadata(&provider_path, false, true).await?;
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    for bindings in deployment.tool_bindings.values_mut() {
        bindings
            .get_mut(&ToolName::try_from("streaming").unwrap())
            .unwrap()
            .filesystem_access = ToolFilesystemAccess::Allowed;
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment.clone()),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "native-external-tool");
    let env = HashMap::from([(
        "NATIVE_ORDER_HTTP_PORT".to_string(),
        native_order_port.to_string(),
    )]);
    let worker_id = executor
        .start_agent_with(&caller_component.id, agent_id.clone(), env, Vec::new())
        .await?;
    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "record_native_order",
            data_value!("A"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    let key = IdempotencyKey::fresh();
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String("native-order".to_string())],
        },
    );

    let missing_id = crate::agent::keyed_agent_id(
        caller_component.environment_id,
        &agent_key!("ToolStreamingCaller", "missing-native-owner"),
    );
    executor
        .invoke_external_tool(
            &missing_id.agent_id,
            golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await
        .expect_err("native admission must not create a missing owner");
    assert!(
        executor.get_worker_metadata(&missing_id).await.is_err(),
        "failed native admission created a durable owner"
    );

    let wrong_fingerprint = golem_common::model::AgentFingerprint(uuid::Uuid::new_v4());
    let error = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            wrong_fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await
        .expect_err("wrong owner fingerprint must be rejected");
    assert!(error.to_string().contains("fingerprint does not match"));

    let output = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = output.result else {
        anyhow::bail!("expected successful scalar external tool result, got {output:?}");
    };
    let Some(SchemaValue::String(scalar)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected string scalar tool result");
    };
    assert_eq!(scalar, "no-stream:native-order");
    assert_eq!(native_order_requests.load(Ordering::SeqCst), 1);

    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "record_native_order",
            data_value!("B"),
        )
        .await?;
    let order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(order, "ATB");

    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        None,
    );
    let cached = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = cached.result else {
        anyhow::bail!("expected cached scalar external tool result, got {cached:?}");
    };
    let Some(SchemaValue::String(scalar)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected cached string scalar tool result");
    };
    assert_eq!(scalar, "no-stream:native-order");
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "completed replay must not repeat the external HTTP effect"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;

    // This is intentionally the first ingress after restart: native admission must cold-load an
    // existing owner, and the completed tool effect must replay rather than execute a second time.
    let restarted = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            key,
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = restarted.result else {
        anyhow::bail!("expected restarted scalar external tool result, got {restarted:?}");
    };
    let Some(SchemaValue::String(scalar)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected restarted string scalar tool result");
    };
    assert_eq!(scalar, "no-stream:native-order");
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "completed replay after executor restart must not repeat the external HTTP effect"
    );

    let reconstructed_order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(reconstructed_order, "ATB");
    assert_eq!(
        reconstructed_order.matches('T').count(),
        1,
        "completed replay must not duplicate the tool side effect"
    );
    assert_eq!(
        native_order_requests.load(Ordering::SeqCst),
        1,
        "owner reconstruction with the deployment removed must replay the recorded HTTP result instead of running the effect live"
    );

    // Warm the read-only cache: once populated, a cache hit adds no invocation entries.
    let cache_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let before = executor.oplog_max_index(&worker_id).await?;
        let _: String = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "read_owner_file",
                data_value!("/native-tool-order.log"),
            )
            .await?
            .into_typed()?;
        if executor.oplog_max_index(&worker_id).await? == before {
            break;
        }
        anyhow::ensure!(
            std::time::Instant::now() < cache_deadline,
            "read_owner_file did not become cacheable"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let error_input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String("native-error".to_string())],
        },
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let failed_mutation = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            error_input,
            InvocationContextStack::fresh(),
            callers::account(context.account_id),
            None,
        )
        .await?;
    assert!(matches!(
        failed_mutation.result,
        AgentInvocationResult::ExternalTool { result: Err(_) }
    ));

    let before_read = executor.oplog_max_index(&worker_id).await?;
    let final_order: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(final_order, "ATBE");
    assert!(
        executor.oplog_max_index(&worker_id).await? > before_read,
        "a mutating tool error must invalidate the read-only cache"
    );

    let fresh = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input,
            InvocationContextStack::fresh(),
            callers::account(context.account_id),
            None,
        )
        .await?;
    assert!(matches!(
        fresh.result,
        AgentInvocationResult::ExternalTool { result: Ok(_) }
    ));
    assert_eq!(native_order_requests.load(Ordering::SeqCst), 2);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn tool_guest_invocation_id_names_its_public_owner_and_can_call_an_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        wrap_component_service: Some(Arc::new(|inner| {
            Arc::new(BaselineOwnerComponentService {
                inner,
                owner_loads: Default::default(),
                http_port: 0,
                extra_env: Default::default(),
                plugins: Default::default(),
            })
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let BaselineToolDeployment {
        component,
        mut deployment,
        ..
    } = BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let type_id = deployment.registered_tools[&tool].type_id;
    // This scenario compares standalone and hosted identities on the same component.
    let agent_owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName("ToolStreamingCaller".into()),
    };
    let mut hosted_bindings = deployment.tool_bindings[&ToolBindingOwner::ComponentBaseline {
        component_id: component.id,
    }]
        .clone();
    for binding in hosted_bindings.values_mut() {
        binding.owner = agent_owner.clone();
    }
    deployment
        .tool_bindings
        .insert(agent_owner, hosted_bindings);
    environment_state.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(deployment),
    );
    let hosted = executor
        .start_agent(&component.id, agent_key!("ToolStreamingCaller", "guest-id"))
        .await?;
    let fingerprint = executor.get_worker_metadata(&hosted).await?.fingerprint;
    for standalone in [true, false] {
        let key = IdempotencyKey::fresh();
        let request_key =
            InvocationRequestKey::external(executor.auth_ctx().idempotency_scope(), Some(&key));
        let call = executor.standalone_tool(
            &component,
            type_id,
            "streaming",
            "invocation-id",
            &key,
            InvocationIdInput {
                rpc_name: standalone.then(|| "standalone-guest-id".into()),
            }
            .into_typed_schema_value()?,
        )?;
        let owner = if standalone {
            call.owned.agent_id
        } else {
            hosted.agent_id
        };
        let expected = if standalone {
            OwnedInvocationId::new(InvocationOwner::Tool(tool.clone()), call.invocation_id)
        } else {
            request_key.finalize(owner, fingerprint, "tool:streaming/invocation-id")
        };
        let result = if standalone {
            call.attach(&executor).await?.result().await?
        } else {
            let mut request = call.request;
            request.target = Some(id_target(&hosted));
            request.idempotency_key = Some(key.into());
            request.expected_callee_fingerprint = Some(fingerprint.0.into());
            request.external_tool.as_mut().unwrap().fresh_owner = false;
            executor.invoke_agent_session(request).await?
        };
        let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
            anyhow::bail!("expected a tool result");
        };
        let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
        let PublicExternalToolResult::Success(result) = result else {
            anyhow::bail!("tool failed: {result:?}");
        };
        assert_eq!(
            result.result.unwrap().value(),
            &SchemaValue::String(expected.to_string())
        );
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[derive(Default)]
struct BaselineOwnerPlugins {
    baseline: Vec<golem_common::model::component::InstalledPlugin>,
    agent: Vec<golem_common::model::component::InstalledPlugin>,
}

struct BaselineOwnerComponentService {
    inner: Arc<dyn ComponentService>,
    owner_loads: Arc<AtomicUsize>,
    http_port: u16,
    extra_env: BTreeMap<String, String>,
    plugins: Arc<std::sync::RwLock<BaselineOwnerPlugins>>,
}

#[async_trait::async_trait]
impl ComponentService for BaselineOwnerComponentService {
    async fn get(
        &self,
        engine: &Engine,
        id: ComponentId,
        revision: ComponentRevision,
    ) -> Result<(Component, ComponentMetadata), WorkerExecutorError> {
        let metadata = self.inner.get_metadata(id, Some(revision)).await?;
        if metadata.component_name.0 == "virtual-native-policy" {
            self.owner_loads.fetch_add(1, Ordering::SeqCst);
        }
        if metadata.component_name.0 == "virtual-native-policy-failed" {
            return Err(WorkerExecutorError::InvalidRequest {
                details: "primary instantiation refused".into(),
            });
        }
        let (component, _) = self.inner.get(engine, id, revision).await?;
        Ok((component, self.get_metadata(id, Some(revision)).await?))
    }

    async fn get_metadata(
        &self,
        id: ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<ComponentMetadata, WorkerExecutorError> {
        let mut component = self.inner.get_metadata(id, revision).await?;
        if component
            .component_name
            .0
            .starts_with("virtual-native-policy")
        {
            let permissions = component
                .metadata
                .agent_type_provision_configs()
                .get(&AgentTypeName("ToolStreamingCaller".to_string()))
                .unwrap()
                .initial_permissions
                .clone();
            component.metadata = component.metadata.with_component_config(
                Default::default(),
                ComponentProvisionConfig {
                    initial_permissions: permissions,
                    plugins: self.plugins.read().unwrap().baseline.clone(),
                    env: BTreeMap::from([
                        (
                            "NATIVE_ORDER_HTTP_PORT".to_string(),
                            self.http_port.to_string(),
                        ),
                        ("FORBID_AGENT_CONSTRUCTION".to_string(), "true".to_string()),
                    ])
                    .into_iter()
                    .chain(self.extra_env.clone())
                    .collect(),
                    ..Default::default()
                },
            );
            let mut provisions = component.metadata.agent_type_provision_configs().clone();
            provisions
                .get_mut(&AgentTypeName("ToolStreamingCaller".into()))
                .unwrap()
                .plugins = self.plugins.read().unwrap().agent.clone();
            component.metadata = component.metadata.with_provision_configs(provisions);
        }
        Ok(component)
    }

    async fn resolve_component(
        &self,
        reference: String,
        environment: EnvironmentId,
        application: ApplicationId,
        account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(reference, environment, application, account)
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<ComponentMetadata> {
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_all_metadata_for_environment(&self, environment: EnvironmentId) {
        self.inner
            .invalidate_all_metadata_for_environment(environment)
            .await
    }
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_owner_converges_and_recovers_without_repeating_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let component = &fixture.tools.component;
    let provider_component = &fixture.tools.provider;
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    let call = fixture.call(&executor, &IdempotencyKey::fresh().value, "native-order")?;
    let owned = call.owned.clone();
    let request = call.request.clone();

    // Concurrent same-key callers, reverse result observation → one Started and one effect.
    effect_gate.hold_next.store(true, Ordering::SeqCst);
    let (first_session, second_session) =
        tokio::join!(call.attach(&executor), call.attach(&executor));
    let sessions = [first_session?, second_session?];
    tokio::time::timeout(CHECKPOINT_TIMEOUT, effect_gate.arrived.notified()).await?;
    effect_gate.release.notify_one();
    let mut results = Vec::new();
    // Observe responses in reverse caller order while both sessions remain attached.
    for session in sessions.into_iter().rev() {
        results.push(session.result().await?);
    }
    let second = results.remove(0);
    let first = results.remove(0);
    assert_eq!(first, second);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let metadata = executor.get_worker_metadata(&owned).await?;
    assert_eq!(metadata.owner_kind, OwnerKind::StandaloneTool);
    let before = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
    assert!(
        matches!(&before[0].entry, PublicOplogEntry::Create(parameters) if parameters.agent_mode == AgentMode::Durable)
    );
    // Same key, other component → idempotency-key-conflict, first oplog unchanged.
    let mut conflict = request.clone();
    conflict.component_id = Some(provider_component.id.into());
    let error = executor.invoke_agent_session(conflict).await.unwrap_err();
    assert_eq!(
        error
            .invocation_error()
            .expect("typed rejection")
            .rejection_reason(),
        Some(InvocationRejectionReason::IdempotencyConflict)
    );
    assert_eq!(
        before,
        executor.get_oplog(&owned, OplogIndex::INITIAL).await?
    );
    let mut conflict = request.clone();
    let changed_input = ToolValueInput {
        value: "native-error".into(),
    }
    .into_typed_schema_value()?;
    conflict.external_tool.as_mut().unwrap().input =
        Some(changed_input.try_into().map_err(anyhow::Error::msg)?);
    let error = executor.invoke_agent_session(conflict).await.unwrap_err();
    assert_eq!(
        error
            .invocation_error()
            .expect("typed rejection")
            .rejection_reason(),
        Some(InvocationRejectionReason::IdempotencyConflict)
    );
    for error in [
        executor
            .fork_worker(&owned, REJECTED_OPERATION_CUT)
            .await
            .unwrap_err(),
        executor
            .auto_update_worker(&owned, component.revision, false)
            .await
            .unwrap_err(),
        executor
            .manual_update_worker(&owned, component.revision, false)
            .await
            .unwrap_err(),
        executor
            .snapshot_assisted_update_worker(&owned, component.revision, false)
            .await
            .unwrap_err(),
        executor
            .revert(
                &owned,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: REJECTED_OPERATION_CUT,
                }),
            )
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(
                error.downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::NotAnAgent { .. })
            ),
            "{error:#}"
        );
    }
    assert_eq!(
        before,
        executor.get_oplog(&owned, OplogIndex::INITIAL).await?
    );
    drop(executor);
    verify_completed_standalone_after_restart(deps, &fixture, &call, first).await
}

async fn verify_completed_standalone_after_restart(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    call: &StandaloneToolCall,
    first: InvocationSessionResult,
) -> anyhow::Result<()> {
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let owned = &call.owned;
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    // Completed replay after executor restart → same result, one Started/Finished and no new effect.
    assert_eq!(first, call.result(&executor).await?);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(effect_gate.attempts.load(Ordering::SeqCst), 1);
    let oplog = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count(),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
    );
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_scheduled_and_cancelled_invocations_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let effects = &fixture.effects;
    let scheduled_request = |label: &str| -> anyhow::Result<StandaloneToolCall> {
        let mut call = fixture.call(&executor, label, "native-order")?;
        call.request.mode = ProtoInvocationMode::Schedule as i32;
        let due = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1);
        call.request.schedule_at = Some(prost_types::Timestamp {
            seconds: due.as_second(),
            nanos: due.subsec_nanosecond(),
        });
        Ok(call)
    };
    let StandaloneToolCall {
        owned: scheduled_owner,
        request: mut scheduled,
        ..
    } = scheduled_request("scheduled-survives-restart")?;
    let due_after_restart = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10);
    scheduled.schedule_at = Some(prost_types::Timestamp {
        seconds: due_after_restart.as_second(),
        nanos: due_after_restart.subsec_nanosecond(),
    });
    let StandaloneToolCall {
        owned: pending_owner,
        invocation_id: pending_id,
        request: pending,
    } = scheduled_request("cancelled-due-pending")?;
    let StandaloneToolCall {
        owned: cancelled_owner,
        invocation_id: cancelled_id,
        request: mut cancelled,
    } = scheduled_request("cancelled-across-restart")?;
    let future = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    cancelled.schedule_at = Some(prost_types::Timestamp {
        seconds: future.as_second(),
        nanos: 0,
    });
    executor.invoke_agent_session(scheduled.clone()).await?;
    executor.invoke_agent_session(pending.clone()).await?;
    executor.invoke_agent_session(cancelled.clone()).await?;
    for owner in [&scheduled_owner, &pending_owner, &cancelled_owner] {
        let oplog = executor.get_oplog(owner, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingAgentInvocation(_)))
                .count(),
            1
        );
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        );
    }
    // Schedule pending entry; restart before due → no execution before the deadline.
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        None,
    );
    drop(executor);
    verify_scheduled_and_cancelled_after_restart(
        deps,
        &fixture,
        ScheduledInvocations {
            scheduled,
            pending_owner,
            pending_id,
            pending,
            cancelled_owner,
            cancelled_id,
            cancelled,
            due_after_restart,
        },
    )
    .await
}

struct ScheduledInvocations {
    scheduled: InvocationStart,
    pending_owner: OwnedAgentId,
    pending_id: InvocationId,
    pending: InvocationStart,
    cancelled_owner: OwnedAgentId,
    cancelled_id: InvocationId,
    cancelled: InvocationStart,
    due_after_restart: jiff::Timestamp,
}

async fn verify_scheduled_and_cancelled_after_restart(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    calls: ScheduledInvocations,
) -> anyhow::Result<()> {
    let ScheduledInvocations {
        scheduled,
        pending_owner,
        pending_id,
        pending,
        cancelled_owner,
        cancelled_id,
        cancelled,
        due_after_restart,
    } = calls;
    let context = &fixture.context;
    let overrides = &fixture.overrides;
    let effects = &fixture.effects;
    let executor = start_with_overrides(deps, context, overrides.clone()).await?;
    assert!(
        jiff::Timestamp::now() < due_after_restart,
        "restart must precede the scheduled deadline"
    );
    assert!(
        executor
            .cancel_invocation(&pending_owner, &pending_id)
            .await?
    );
    assert!(
        executor
            .cancel_invocation(&cancelled_owner, &cancelled_id)
            .await?
    );
    fixture.release_wakes.cancel();
    let mut await_scheduled = scheduled;
    await_scheduled.mode = ProtoInvocationMode::Await as i32;
    await_scheduled.schedule_at = None;
    executor.invoke_agent_session(await_scheduled).await?;
    assert!(
        jiff::Timestamp::now() >= due_after_restart,
        "the scheduled invocation completed before its deadline"
    );
    executor.invoke_agent_session(pending).await?;
    executor.invoke_agent_session(cancelled).await?;
    // Pending and scheduled cancellation → cancelled status and zero additional effect.
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    for (owner, id) in [
        (&pending_owner, pending_id),
        (&cancelled_owner, cancelled_id),
    ] {
        let summary = executor
            .get_invocation(&owner.agent_id, owner.environment_id, id)
            .await?
            .expect("invocation lookup")
            .expect("cancelled invocation remains readable");
        assert_eq!(
            summary.state,
            golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Cancelled
                as i32
        );
    }
    let pending_oplog = executor
        .get_oplog(&pending_owner, OplogIndex::INITIAL)
        .await?;
    assert!(
        !pending_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert_eq!(
        pending_oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::CancelPendingInvocation(_)))
            .count(),
        1
    );
    let cancelled_oplog = executor
        .get_oplog(&cancelled_owner, OplogIndex::INITIAL)
        .await?;
    assert!(
        !cancelled_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert_eq!(
        cancelled_oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::CancelPendingInvocation(_)))
            .count(),
        1
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_invalid_activation_does_not_create_an_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    // Both deployment and canonical-command validation precede the durable Create pin.
    let StandaloneToolCall {
        owned: unaccepted_owner,
        request: mut unaccepted,
        ..
    } = fixture.call(&executor, "standalone-unaccepted", "standalone-unaccepted")?;
    unaccepted
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(999);
    let error = executor
        .invoke_agent_session(unaccepted.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected { worker_error: Some(WorkerExecutorError::InvalidRequest { details }), .. })
                if details == "external tool deployment revision does not match"
        ),
        "{error:#}"
    );
    assert!(
        executor
            .get_worker_metadata(&unaccepted_owner)
            .await
            .is_err()
    );
    assert!(
        executor
            .stored_oplog(&unaccepted_owner.agent_id)
            .await
            .is_empty()
    );
    unaccepted
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = None;
    unaccepted.external_tool.as_mut().unwrap().command_path = vec!["not-a-command".into()];
    let error = executor.invoke_agent_session(unaccepted).await.unwrap_err();
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected { worker_error: Some(WorkerExecutorError::InvalidRequest { details }), .. })
                if details.contains("canonical names")
        ),
        "{error:#}"
    );
    assert!(
        executor
            .get_worker_metadata(&unaccepted_owner)
            .await
            .is_err()
    );
    assert!(
        executor
            .stored_oplog(&unaccepted_owner.agent_id)
            .await
            .is_empty()
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_create_pin_survives_loss_before_pending_and_unavailable_discovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let discovery = Arc::new(ReorderedToolActivationService::default());
    let StandaloneSetup { fixture, executor } = StandaloneFixture::start_with_environment(
        last_unique_id,
        deps,
        provider,
        caller,
        Some(discovery.clone()),
    )
    .await?;
    *discovery.first_deployment.write().unwrap() = Some(Arc::new(fixture.tools.deployment.clone()));
    discovery.release_first_call();
    let call = fixture.call(&executor, "create-before-pending", "native-order")?;
    let mut gate = executor
        .gate_before_next_oplog_commit(&call.owned.agent_id, |entry| {
            matches!(entry, OplogEntry::PendingAgentInvocation { .. })
        })
        .await;
    {
        let accepting = call.attach(&executor);
        tokio::pin!(accepting);
        tokio::select! {
            _ = gate.entered() => {}
            _ = &mut accepting => panic!("acceptance escaped the Pending commit gate"),
        }
    }
    let before = executor.stored_oplog(&call.owned.agent_id).await;
    assert_eq!(
        before.len(),
        1,
        "only Create may be durable before acceptance"
    );
    let OplogEntry::Create { parameters, .. } = &before[0] else {
        panic!("missing Create");
    };
    let pin = parameters
        .standalone_tool
        .as_ref()
        .expect("standalone pin")
        .activation
        .clone();
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    // Refuse the buffered Pending at storage, rather than letting shutdown drain it.
    take_agent_oplog_over_at_epoch(deps, &fixture.context, &call.owned, 1).await?;
    gate.release();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    assert_eq!(
        executor.stored_oplog(&call.owned.agent_id).await,
        before,
        "shutdown must not commit the unaccepted Pending entry"
    );
    drop(executor);
    discovery.unavailable.store(true, Ordering::SeqCst);
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let assigned = executor
        .client
        .clone()
        .assign_shards(AssignShardsRequest {
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(ProtoShardId { value: 0 }),
                epoch: 1,
            }],
            number_of_shards: 1,
            revision: 1,
            incarnation_id: "5eed0000-0000-4000-8000-000000000001".into(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        assigned.result,
        Some(assign_shards_response::Result::Success(_))
    ));
    let pinned_revision = pin.registered_tool.deployment_revision;
    let mismatched_revision = pinned_revision.next()?;
    let mut retry = call.request.clone();
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(mismatched_revision.into());
    let error = executor
        .invoke_agent_session(retry.clone())
        .await
        .expect_err("Create alone must not bypass expected deployment validation");
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected { worker_error: Some(WorkerExecutorError::InvalidRequest { details }), .. })
                if details == "external tool deployment revision does not match"
        ),
        "{error:#}"
    );
    assert_eq!(
        executor.stored_oplog(&call.owned.agent_id).await,
        before,
        "a revision mismatch must leave only the winning Create"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    assert_eq!(discovery.activation_calls(), 1);
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(pinned_revision.into());
    let result = executor.invoke_agent_session(retry.clone()).await?;
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(mismatched_revision.into());
    assert_eq!(
        executor.invoke_agent_session(retry).await?,
        result,
        "an accepted retry must retain its result despite a changed expected revision"
    );
    assert_eq!(
        discovery.activation_calls(),
        1,
        "the Create pin bypasses unavailable discovery"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        executor
            .stored_oplog(&call.owned.agent_id)
            .await
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::PendingAgentInvocation { .. }))
            .count(),
        1,
        "accepted retries must not append another Pending"
    );
    assert_eq!(
        standalone_middleware::accepted_activation(&executor, &call.owned).await?,
        pin
    );
    let fresh = fixture.call(&executor, "no-pin-during-discovery-outage", "native-order")?;
    assert!(fresh.result(&executor).await.is_err());
    assert!(
        executor
            .stored_oplog(&fresh.owned.agent_id)
            .await
            .is_empty()
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_accepted_revision_precedence_running_and_reconstructed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let call = fixture.call(&executor, "revision-precedence", "native-order")?;
    fixture.effect_gate.hold_next.store(true, Ordering::SeqCst);
    let original = call.attach(&executor).await?;
    tokio::time::timeout(CHECKPOINT_TIMEOUT, fixture.effect_gate.arrived.notified()).await?;
    let mut retry = call.request.clone();
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(999);
    let mut retried_call = fixture.call(&executor, "revision-precedence", "native-order")?;
    retried_call.request = retry.clone();
    let follower = retried_call.attach(&executor).await?;
    fixture.effect_gate.release.notify_one();
    let result = original.result().await?;
    assert_eq!(follower.result().await?, result);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);

    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    assert_eq!(executor.invoke_agent_session(retry.clone()).await?, result);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);

    let changed_input = ToolValueInput {
        value: "native-error".into(),
    }
    .into_typed_schema_value()?;
    retry.external_tool.as_mut().unwrap().input =
        Some(changed_input.try_into().map_err(anyhow::Error::msg)?);
    let error = executor.invoke_agent_session(retry).await.unwrap_err();
    assert_eq!(
        error
            .invocation_error()
            .expect("typed rejection")
            .rejection_reason(),
        Some(InvocationRejectionReason::IdempotencyConflict)
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        executor
            .stored_oplog(&call.owned.agent_id)
            .await
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::PendingAgentInvocation { .. }))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_checkpoint_crashes_do_not_repeat_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        mut executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let context = &fixture.context;
    let component = &fixture.tools.component;
    let deployment = &fixture.tools.deployment;
    let environment_state = &fixture.environment;
    let overrides = &fixture.overrides;
    let tool_name = ToolName::try_from("streaming").unwrap();
    let host_deployment = fixture.tools.replaced_by_host(&tool_name);
    for (value, before_crash, after_recovery) in [
        ("standalone-before-effect", 0, 1),
        ("standalone-after-effect", 2, 2),
    ] {
        let call = fixture.call(&executor, value, value)?;
        let checkpoint = stop_at_effect_checkpoint(
            &mut fixture.checkpoints,
            &executor,
            &call,
            value,
            &fixture.effects,
            before_crash,
        )
        .await?;
        if value == "standalone-after-effect" {
            environment_state.set_tool_deployment(
                context.default_environment_id,
                component.id,
                component.revision,
                Some(host_deployment.clone()),
            );
        }
        drop(executor);
        drop(checkpoint);
        executor = start_with_overrides(deps, context, overrides.clone()).await?;
        replay_effect_checkpoint(&mut fixture.checkpoints, &executor, &call, value).await?;
        // Before/after recorded effect → recovery adds only the missing effect, never a duplicate.
        assert_eq!(fixture.effects.load(Ordering::SeqCst), after_recovery);
        assert_eq!(
            fixture.effect_gate.attempts.load(Ordering::SeqCst),
            after_recovery
        );
        environment_state.set_tool_deployment(
            context.default_environment_id,
            component.id,
            component.revision,
            Some(deployment.clone()),
        );
        let oplog = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
                .count(),
            1
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .count(),
            1
        );
        OplogShape::of(&oplog).assert_settled();
    }
    Ok(())
}

async fn stop_at_effect_checkpoint(
    checkpoints: &mut CrashCheckpointServer,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    value: &str,
    effects: &AtomicUsize,
    before_crash: usize,
) -> anyhow::Result<CrashCheckpoint> {
    call.start(executor).await?;
    let checkpoint = checkpoints.reach(value).await?;
    assert_eq!(
        effects.load(Ordering::SeqCst),
        before_crash,
        "effect count at {value}"
    );
    Ok(checkpoint)
}

async fn replay_effect_checkpoint(
    checkpoints: &mut CrashCheckpointServer,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    value: &str,
) -> anyhow::Result<()> {
    checkpoints.reach(value).await?.release().unwrap();
    call.result(executor).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_promise_completion_survives_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        mut executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let call = fixture.call(&executor, "standalone-promise", "standalone-promise")?;
    let promise = suspend_standalone_at_promise(&mut fixture, &executor, &call).await?;
    drop(executor);
    executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    complete_standalone_promise_after_restart(&fixture, &executor, &call, promise).await
}

async fn suspend_standalone_at_promise(
    fixture: &mut StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
) -> anyhow::Result<PromiseId> {
    call.start(executor).await?;
    let promise = fixture.promises.reach("standalone-promise").await?;
    wait_for_promise_checkpoint_to_await(executor, &call.owned.agent_id, &promise).await?;
    let fingerprint = executor.get_worker_metadata(&call.owned).await?.fingerprint;
    Ok(PromiseId {
        agent_id: call.owned.agent_id,
        fingerprint,
        oplog_idx: promise.oplog_index,
    })
}

async fn complete_standalone_promise_after_restart(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    promise: PromiseId,
) -> anyhow::Result<()> {
    executor
        .complete_promise(
            &fixture.context.default_environment_id,
            &promise,
            b"continue".to_vec(),
        )
        .await?;
    call.result(executor).await?;
    // Promise completion after reconstruction → one external effect.
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_ambiguous_http_retry_keeps_its_durable_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        fixture,
        mut executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let call = fixture.call(
        &executor,
        "standalone-held-effect",
        "standalone-held-effect",
    )?;
    let attempts = commit_effect_without_http_response(&fixture, &executor, &call).await?;
    drop(executor);
    fixture.effect_gate.release.notify_one();
    executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    verify_ambiguous_retry_after_restart(&fixture, &executor, &call, attempts).await
}

async fn commit_effect_without_http_response(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
) -> anyhow::Result<usize> {
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    effect_gate.hold_next.store(true, Ordering::SeqCst);
    call.start(executor).await?;
    tokio::time::timeout(CHECKPOINT_TIMEOUT, effect_gate.arrived.notified()).await?;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let attempts_before_crash = effect_gate.attempts.load(Ordering::SeqCst);
    let before_response = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert!(before_response.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "http::client::send")
            && !before_response.iter().any(|terminal| matches!(&terminal.entry, PublicOplogEntry::End(end) if end.start_index == entry.oplog_index))
    }), "effect happened while its HTTP Start still had no End");
    Ok(attempts_before_crash)
}

async fn verify_ambiguous_retry_after_restart(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    attempts_before_crash: usize,
) -> anyhow::Result<()> {
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    call.result(executor).await?;
    // Effect before End, executor loss → one retry attempt and no additional peer effect.
    assert_eq!(
        effect_gate.attempts.load(Ordering::SeqCst),
        attempts_before_crash + 1
    );
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "the external peer deduplicates the ambiguous retry by its durable HTTP key"
    );
    let recovered = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(
        recovered
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count(),
        1
    );
    assert!(incomplete_starts_before(&recovered, OplogIndex::from_u64(u64::MAX)).is_empty());
    OplogShape::of(&recovered).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_retention_repairs_timers_and_fences_old_incarnations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    // Retention delivery runs until the replacement-incarnation phase explicitly pauses it.
    fixture.release_wakes.cancel();
    let owners = commit_terminal_before_retention_timer_insert(&mut fixture, &executor).await?;
    drop(executor);
    let executor = repair_retention_timers_after_restart(deps, &fixture, &owners).await?;
    drop(executor);
    verify_old_timer_cannot_delete_replacement(deps, &fixture, &owners).await
}

struct RetentionOwners {
    owned: OwnedAgentId,
    request: InvocationStart,
    fingerprint: AgentFingerprint,
    suspended_owner: OwnedAgentId,
    timer_crash_owner: OwnedAgentId,
    timer_crash: InvocationStart,
}

async fn commit_terminal_before_retention_timer_insert(
    fixture: &mut StandaloneFixture,
    executor: &TestWorkerExecutor,
) -> anyhow::Result<RetentionOwners> {
    let original = fixture.call(executor, "standalone-retained", "native-order")?;
    original.result(executor).await?;
    let owned = original.owned;
    let request = original.request;
    let metadata = executor.get_worker_metadata(&owned).await?;
    let retention_insert = &fixture.retention_insert;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    let StandaloneToolCall {
        owned: suspended_owner,
        request: mut suspended,
        ..
    } = fixture.call(executor, "retention-suspended", "standalone-promise")?;
    suspended.mode = ProtoInvocationMode::Schedule as i32;
    executor.invoke_agent_session(suspended).await?;
    let suspended_promise = fixture.promises.reach("standalone-promise").await?;
    wait_for_promise_checkpoint_to_await(executor, &suspended_owner.agent_id, &suspended_promise)
        .await?;
    let StandaloneToolCall {
        owned: timer_crash_owner,
        request: timer_crash,
        ..
    } = fixture.call(
        executor,
        "standalone-retention-crash",
        "standalone-retention-crash",
    )?;
    retention_insert.hold_next.store(true, Ordering::SeqCst);
    let mut trigger = timer_crash.clone();
    trigger.mode = ProtoInvocationMode::Schedule as i32;
    executor.invoke_agent_session(trigger).await?;
    tokio::time::timeout(CHECKPOINT_TIMEOUT, retention_insert.arrived.notified()).await?;
    // Terminal persisted, timer insertion lost → cold load must repair deletion.
    assert!(
        executor
            .stored_oplog(&timer_crash_owner.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
    );
    assert!(
        storage
            .get_action(&ScheduleId::for_finished_invocation(&timer_crash_owner))
            .await?
            .is_none()
    );
    Ok(RetentionOwners {
        owned,
        request,
        fingerprint: metadata.fingerprint,
        suspended_owner,
        timer_crash_owner,
        timer_crash,
    })
}

async fn repair_retention_timers_after_restart(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    owners: &RetentionOwners,
) -> anyhow::Result<TestWorkerExecutor> {
    let RetentionOwners {
        owned,
        request,
        suspended_owner,
        timer_crash_owner,
        timer_crash,
        ..
    } = owners;
    let context = &fixture.context;
    let overrides = &fixture.overrides;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    // Also exercise cold-load repair of a missing timer for an older completed owner.
    storage
        .cancel(&ScheduleId::for_finished_invocation(owned))
        .await?;
    let mut expired = overrides.clone();
    expired.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = Duration::ZERO;
    }));
    let executor = start_with_overrides(deps, context, expired).await?;
    let mut timer_lookup = timer_crash.clone();
    timer_lookup.mode = ProtoInvocationMode::Lookup as i32;
    let _ = executor.invoke_agent_session(timer_lookup).await;
    wait_for_retention_deletion(&executor, timer_crash_owner)
        .await
        .expect("crash-before-insert did not repair the retention timer on load");
    assert!(
        executor
            .stored_oplog(&timer_crash_owner.agent_id)
            .await
            .is_empty()
    );
    let mut lookup = request.clone();
    lookup.mode = ProtoInvocationMode::Lookup as i32;
    // Deletion may cancel the lookup's response lease after cold hydration.
    let _ = executor.invoke_agent_session(lookup).await;
    wait_for_retention_deletion(&executor, owned)
        .await
        .expect("reconstructed finished owner was not retained for deletion");
    // Completed owners deleted; suspended promise owner remains without a deletion timer.
    assert!(executor.stored_oplog(&owned.agent_id).await.is_empty());
    assert!(executor.get_worker_metadata(suspended_owner).await.is_ok());
    assert!(
        storage
            .get_action(&ScheduleId::for_finished_invocation(suspended_owner))
            .await?
            .is_none()
    );
    let archive_id = ScheduleId::fresh();
    storage
        .insert(
            archive_id,
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1),
            ShardId::new(0),
            &serialize(&ScheduledAction::ArchiveOplog {
                account_id: context.account_id,
                owned_agent_id: timer_crash_owner.clone(),
                agent_mode: AgentMode::Durable,
                last_oplog_index: ARCHIVE_LAST_INDEX,
                next_after: Duration::from_secs(1),
            })
            .map_err(anyhow::Error::msg)?,
        )
        .await?;
    tokio::time::timeout(CHECKPOINT_TIMEOUT, async {
        while storage.get_action(&archive_id).await.unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("archive action for a deleted owner was not acknowledged");
    assert!(
        executor
            .stored_oplog(&timer_crash_owner.agent_id)
            .await
            .is_empty()
    );
    Ok(executor)
}

async fn verify_old_timer_cannot_delete_replacement(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    owners: &RetentionOwners,
) -> anyhow::Result<()> {
    let RetentionOwners {
        owned,
        request,
        fingerprint,
        ..
    } = owners;
    let context = &fixture.context;
    let overrides = &fixture.overrides;
    let effects = &fixture.effects;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();

    // A retry after retention creates a new incarnation at the same T3 address.
    // Deliver an old timer after that Create; the replacement must remain intact.
    let mut expired_replacement = overrides.clone();
    expired_replacement.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = Duration::ZERO;
    }));
    let release_replacement_deletion = CancellationToken::new();
    expired_replacement.wrap_scheduler_storage = Some(Arc::new({
        let release = release_replacement_deletion.clone();
        move |inner| {
            Arc::new(PausedScheduler {
                inner,
                release: release.clone(),
                invocation_wake: Default::default(),
                acknowledged: Default::default(),
            })
        }
    }));
    let executor = start_with_overrides(deps, context, expired_replacement).await?;
    let mut replacement_request = request.clone();
    replacement_request.external_tool.as_mut().unwrap().input = fixture
        .call(&executor, "retention-replacement", "retention-replacement")?
        .request
        .external_tool
        .unwrap()
        .input;
    executor.invoke_agent_session(replacement_request).await?;
    let replacement = executor.get_worker_metadata(owned).await?;
    assert_ne!(*fingerprint, replacement.fingerprint);
    assert_eq!(replacement.status, AgentStatus::Idle);
    assert!(
        executor
            .stored_oplog(&owned.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
    );
    let action = ScheduledAction::DeleteFinishedInvocation {
        owned_agent_id: owned.clone(),
        fingerprint: *fingerprint,
    };
    storage
        .cancel(&ScheduleId::for_finished_invocation(owned))
        .await?;
    let now = jiff::Timestamp::now();
    let assignment = ShardAssignment::unexpiring(1, [ShardId::new(0)]);
    storage
        .insert(
            ScheduleId::for_finished_invocation(owned),
            now,
            ShardId::new(0),
            &serialize(&action).map_err(anyhow::Error::msg)?,
        )
        .await?;
    release_replacement_deletion.cancel();
    tokio::time::timeout(CHECKPOINT_TIMEOUT, async {
        while storage.count_due(now, &assignment).await.unwrap() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stale retention action was not acknowledged");
    assert_eq!(
        executor.get_worker_metadata(owned).await?.fingerprint,
        replacement.fingerprint
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_retains_startup_failure_and_reschedules_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let context = &fixture.context;
    let component = &fixture.tools.component;
    let deployment = fixture.tools.deployment.clone();
    let environment_state = &fixture.environment;
    let overrides = &fixture.overrides;
    let retention_insert = &fixture.retention_insert;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    let failed_component = executor
        .component_dep(&context.default_environment_id, caller)
        .name("virtual-native-policy-failed")
        .store()
        .await?;
    let mut failed_deployment = deployment;
    let baseline = ToolBindingOwner::ComponentBaseline {
        component_id: component.id,
    };
    let mut bindings = failed_deployment.tool_bindings.remove(&baseline).unwrap();
    let failed_baseline = ToolBindingOwner::ComponentBaseline {
        component_id: failed_component.id,
    };
    for binding in bindings.values_mut() {
        binding.owner = failed_baseline.clone();
    }
    failed_deployment
        .tool_bindings
        .insert(failed_baseline, bindings);
    environment_state.set_tool_deployment(
        context.default_environment_id,
        failed_component.id,
        failed_component.revision,
        Some(failed_deployment),
    );
    let StandaloneToolCall {
        owned: failed_owner,
        invocation_id: failed_id,
        request: mut failed_start,
    } = fixture.call(
        &executor,
        "standalone-startup-failure",
        "standalone-startup-failure",
    )?;
    failed_start.component_id = Some(failed_component.id.into());
    failed_start.mode = ProtoInvocationMode::Schedule as i32;
    drop(executor);
    let hold_deletion = CancellationToken::new();
    let mut short_retention = overrides.clone();
    short_retention.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = INITIAL_FAILURE_RETENTION;
    }));
    short_retention.wrap_scheduler_storage = Some(Arc::new({
        let release = hold_deletion.clone();
        let gate = retention_insert.clone();
        move |inner| {
            Arc::new(PausedScheduler {
                inner: Arc::new(retention_storage::HoldRetentionInsert {
                    inner,
                    gate: gate.clone(),
                }),
                release: release.clone(),
                invocation_wake: Default::default(),
                acknowledged: Default::default(),
            })
        }
    }));
    let executor = start_with_overrides(deps, context, short_retention.clone()).await?;
    executor.invoke_agent_session(failed_start.clone()).await?;
    executor
        .wait_for_status(&failed_owner, AgentStatus::Failed, CHECKPOINT_TIMEOUT)
        .await?;
    let failed_history = executor.stored_oplog(&failed_owner.agent_id).await;
    // Primary instantiation refused → retained Error, no invocation Started, deletion timer present.
    assert!(
        failed_history
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Error { .. }))
    );
    let failed_oplog = executor
        .get_oplog(&failed_owner, OplogIndex::INITIAL)
        .await?;
    assert!(
        !failed_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert!(
        storage
            .get_action(&ScheduleId::for_finished_invocation(&failed_owner))
            .await?
            .is_some()
    );
    let failed_summary = executor
        .get_invocation(
            &failed_owner.agent_id,
            failed_owner.environment_id,
            failed_id,
        )
        .await?
        .expect("the failed standalone invocation must remain readable")
        .expect("the accepted invocation must have a summary");
    assert_eq!(
        failed_summary.state,
        InvocationLifecycleState::Failed as i32
    );
    drop(executor);
    verify_retained_startup_failure_after_restart(
        deps,
        &fixture,
        short_retention,
        RetainedStartupFailure {
            owner: failed_owner,
            request: failed_start,
            history: failed_history,
            invocation_id: failed_id,
            summary: failed_summary,
        },
        hold_deletion,
    )
    .await
}

struct RetainedStartupFailure {
    owner: OwnedAgentId,
    request: InvocationStart,
    history: Vec<OplogEntry>,
    invocation_id: InvocationId,
    summary: InvocationSummary,
}

async fn verify_retained_startup_failure_after_restart(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    mut short_retention: TestExecutorOverrides,
    failure: RetainedStartupFailure,
    hold_deletion: CancellationToken,
) -> anyhow::Result<()> {
    let RetainedStartupFailure {
        owner: failed_owner,
        request: mut failed_start,
        history: failed_history,
        invocation_id: failed_id,
        summary: failed_summary,
    } = failure;
    let context = &fixture.context;
    let retention_insert = &fixture.retention_insert;
    short_retention.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = EXTENDED_FAILURE_RETENTION;
    }));
    let executor = start_with_overrides(deps, context, short_retention).await?;
    assert_eq!(
        executor.get_worker_metadata(&failed_owner).await?.status,
        AgentStatus::Failed
    );
    assert_eq!(
        executor.stored_oplog(&failed_owner.agent_id).await,
        failed_history
    );
    assert_eq!(
        executor
            .get_invocation(
                &failed_owner.agent_id,
                failed_owner.environment_id,
                failed_id
            )
            .await?
            .expect("a restart must not hide the failed invocation"),
        Some(failed_summary),
        "the public summary must retain its terminal failure after restart"
    );
    // Same-key lookup after restart → same typed failure, unchanged retained history.
    failed_start.mode = ProtoInvocationMode::Await as i32;
    let failure = tokio::time::timeout(
        FAILURE_LOOKUP_TIMEOUT,
        executor.invoke_agent_session(failed_start),
    )
    .await
    .expect("a retained primary startup failure must answer a same-key caller");
    let failure = failure.expect_err("a terminal startup failure became a success");
    assert!(
        matches!(
            failure.invocation_error(),
            Some(InvocationError::Failed { .. })
        ),
        "the same-key caller gets the failure outcome, not a rejection: {failure:#}"
    );
    let Some(WorkerExecutorError::FailedToResumeAgent { reason, .. }) = failure.worker_error()
    else {
        anyhow::bail!("expected FailedToResumeAgent: {failure:#}");
    };
    assert!(
        matches!(reason.as_ref(), WorkerExecutorError::Runtime { details } if details == "primary instantiation refused"),
        "{failure:#}"
    );
    assert_eq!(
        executor.stored_oplog(&failed_owner.agent_id).await,
        failed_history,
        "reading the retained failure must not execute the owner again"
    );
    // Old retention deadline → rescheduled deletion, not premature removal.
    hold_deletion.cancel();
    tokio::time::timeout(CHECKPOINT_TIMEOUT, retention_insert.rescheduled.notified()).await?;
    assert_eq!(
        executor.get_worker_metadata(&failed_owner).await?.status,
        AgentStatus::Failed
    );
    wait_for_retention_deletion(&executor, &failed_owner)
        .await
        .expect("terminal startup failure was not deleted by retention after restart");
    assert!(
        executor
            .stored_oplog(&failed_owner.agent_id)
            .await
            .is_empty()
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn ephemeral_external_tool_owner_converges_and_uses_component_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let NativeOrderHttpServer {
        port: http_port,
        server: _server,
        effects,
    } = start_native_order_http_server(None).await;
    let owner_loads = Arc::new(AtomicUsize::new(0));
    let loads = owner_loads.clone();
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting =
                golem_worker_executor::services::golem_config::SnapshotPolicy::EveryNInvocation {
                    count: 1,
                };
        })),
        environment_state_service: Some(environment_state.clone()),
        wrap_component_service: Some(Arc::new(move |inner| {
            Arc::new(BaselineOwnerComponentService {
                inner,
                owner_loads: loads.clone(),
                http_port,
                extra_env: Default::default(),
                plugins: Default::default(),
            })
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .name("virtual-native-policy")
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    let agent_owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName("ToolStreamingCaller".to_string()),
    };
    let mut bindings = deployment
        .tool_bindings
        .remove(&agent_owner)
        .expect("caller bindings");
    let baseline_owner = ToolBindingOwner::ComponentBaseline {
        component_id: caller_component.id,
    };
    for binding in bindings.values_mut() {
        binding.owner = baseline_owner.clone();
    }
    bindings
        .get_mut(&ToolName::try_from("streaming").unwrap())
        .unwrap()
        .filesystem_access = ToolFilesystemAccess::Allowed;
    deployment.tool_bindings.insert(baseline_owner, bindings);
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let caller = callers::account(context.account_id);
    let key = IdempotencyKey::fresh();
    let invocation_context = InvocationContextStack::fresh();
    let (first, second) = tokio::join!(
        executor.get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &key,
            &invocation_context,
            caller.clone(),
        ),
        executor.get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &key,
            &invocation_context,
            caller.clone(),
        )
    );
    let first = first?;
    let second = second?;
    assert!(Arc::ptr_eq(&first, &second));
    let owner_id = first.agent_id();
    let owner_owned = OwnedAgentId::new(context.default_environment_id, &owner_id);
    assert_eq!(
        owner_id,
        golem_common::model::AgentId::external_tool_owner(
            context.default_environment_id,
            caller_component.id,
            &key
        )
    );
    let owner_metadata = first.get_latest_worker_metadata().await;
    assert_eq!(owner_metadata.owner_kind, OwnerKind::EphemeralExternalTool);
    assert_eq!(owner_metadata.agent_mode, AgentMode::Ephemeral);
    assert!(owner_metadata.last_known_status.total_linear_memory_size > 0);
    assert_eq!(
        owner_metadata.fingerprint,
        second.get_latest_worker_metadata().await.fingerprint
    );

    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String("native-order".to_string())],
        },
    );
    let invoke = || {
        executor.invoke_external_tool(
            &owner_id,
            owner_metadata.fingerprint,
            key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
    };
    let mut initializer = first
        .owner_execution()
        .test_gate_next_monotonic_clock_start();
    let check_initialization = async {
        initializer.entered().await;
        let oplog = executor
            .get_oplog(&owner_owned, OplogIndex::INITIAL)
            .await?;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingAgentInvocation(_)))
                .count(),
            1
        );
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        );
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        initializer.release();
        Ok::<_, golem_service_base::error::worker_executor::WorkerExecutorError>(())
    };
    let (output, retry, ()) = tokio::try_join!(invoke(), invoke(), check_initialization)?;
    assert_eq!(output, retry);
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = output.result else {
        anyhow::bail!("expected successful baseline external tool result, got {output:?}");
    };
    let Some(SchemaValue::String(value)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected baseline external tool string result");
    };
    assert_eq!(value, "no-stream:native-order");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 1);
    assert!(
        first.memory_requirement().await?
            >= owner_metadata.last_known_status.total_linear_memory_size
    );
    assert_eq!(
        first.resident_component_charge_requirement().await,
        (
            caller_component.id,
            caller_component.revision,
            owner_metadata.last_known_status.component_size
        ),
    );
    let oplog = executor
        .get_oplog(&owner_owned, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().take_while(|entry| !matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .any(|entry| matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name == "monotonic_clock::now")),
        "the real component's core initializer must run before tool dispatch");
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .count(),
        1
    );

    let interrupted_key = IdempotencyKey::fresh();
    let interrupted = executor
        .get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &interrupted_key,
            &InvocationContextStack::fresh(),
            caller.clone(),
        )
        .await?;
    let interrupted_id = interrupted.agent_id();
    let interrupted_owned = OwnedAgentId::new(context.default_environment_id, &interrupted_id);
    let interrupted_fingerprint = interrupted.get_latest_worker_metadata().await.fingerprint;
    let mut interrupted_gate = executor.gate_next_entity_body_start(&interrupted_id);
    let interrupted_call = || {
        executor.invoke_external_tool(
            &interrupted_id,
            interrupted_fingerprint,
            interrupted_key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
    };
    let crash = async {
        interrupted_gate.entered().await;
        executor.simulated_crash(&interrupted_owned).await
    };
    let (interrupted_result, crash_result) =
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(interrupted_call(), crash)
        })
        .await
        .expect("losing an external owner's Store must terminate its accepted invocation");
    crash_result?;
    interrupted_result.expect_err("ephemeral execution cannot restart after losing its Store");
    interrupted_call()
        .await
        .expect_err("same-key retry must not restart the lost external owner");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 2);
    executor.delete_worker(&interrupted_owned).await?;
    drop(interrupted_gate);
    drop(interrupted);

    let startup_key = IdempotencyKey::fresh();
    let startup = executor
        .get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &startup_key,
            &InvocationContextStack::fresh(),
            caller.clone(),
        )
        .await?;
    let startup_id = startup.agent_id();
    let startup_owned = OwnedAgentId::new(context.default_environment_id, &startup_id);
    let startup_fingerprint = startup.get_latest_worker_metadata().await.fingerprint;
    let mut initializer = startup
        .owner_execution()
        .test_gate_next_monotonic_clock_start();
    let startup_call = || {
        executor.invoke_external_tool(
            &startup_id,
            startup_fingerprint,
            startup_key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
    };
    let interrupt_initialization = async {
        initializer.entered().await;
        initializer.abort_as_restart();
    };
    let (startup_result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(startup_call(), interrupt_initialization)
    })
    .await
    .expect("interrupted core initialization must terminate the accepted tool call");
    startup_result.expect_err("core initialization must not restart an external owner");
    startup_call().await.expect_err(
        "same-key retry must not recreate the component after interrupted initialization",
    );
    assert_eq!(owner_loads.load(Ordering::SeqCst), 3);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let startup_oplog = executor
        .get_oplog(&startup_owned, OplogIndex::INITIAL)
        .await?;
    assert!(
        !startup_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert!(
        startup_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_)))
    );
    executor.delete_worker(&startup_owned).await?;
    drop(startup);

    let fresh_key = IdempotencyKey::fresh();
    let fresh = executor
        .get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &fresh_key,
            &InvocationContextStack::fresh(),
            caller.clone(),
        )
        .await?;
    assert_ne!(fresh.agent_id(), owner_id);

    // Agent exports exist, but an external owner must not construct or update any agent type.
    first
        .enqueue_manual_update(
            caller_component.revision,
            golem_common::model::caller::Caller::anonymous(),
        )
        .await
        .expect_err("virtual owners cannot update a primary guest");
    first
        .clone()
        .invoke(golem_common::model::AgentInvocation::ManualUpdate {
            target_revision: caller_component.revision,
            requester: golem_common::model::caller::Caller::anonymous(),
        })
        .await
        .err()
        .expect("regular ingress cannot execute a primary guest on a virtual owner");

    let lost_id = fresh.agent_id();
    let lost_owned = OwnedAgentId::new(context.default_environment_id, &lost_id);
    let lost_fingerprint = fresh.get_latest_worker_metadata().await.fingerprint;
    let mut body_gate = executor.gate_next_entity_body_start(&lost_id);
    {
        let pending = executor.invoke_external_tool(
            &lost_id,
            lost_fingerprint,
            fresh_key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        );
        tokio::pin!(pending);
        tokio::select! {
            () = body_gate.entered() => {},
            result = &mut pending => anyhow::bail!("invocation ended before body gate: {result:?}"),
        }
        let update_error = executor
            .auto_update_worker(&lost_owned, ComponentRevision::new(1000).unwrap(), false)
            .await
            .expect_err("automatic update must not interrupt a virtual owner's invocation");
        assert!(
            update_error.to_string().contains("NotAnAgent"),
            "unexpected update rejection: {update_error}"
        );
        assert!(
            fresh
                .get_latest_worker_metadata()
                .await
                .last_known_status
                .pending_updates
                .is_empty()
        );
        executor.commit_oplog(&lost_id).await?;
    }
    drop(first);
    drop(second);
    drop(fresh);
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let observed = executor
        .invoke_external_tool(
            &owner_id,
            owner_metadata.fingerprint,
            key,
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await?;
    assert!(matches!(
        observed.result,
        AgentInvocationResult::ExternalTool { result: Ok(_) }
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 4);

    let failed = executor
        .invoke_external_tool(
            &lost_id,
            lost_fingerprint,
            fresh_key,
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input,
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await
        .expect_err("accepted ephemeral execution must not restart after executor loss");
    assert!(failed.to_string().contains("ephemeral"), "{failed}");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 4);
    executor.delete_worker(&lost_owned).await?;
    executor.delete_worker(&owner_owned).await?;
    drop(body_gate);

    Ok(())
}

#[test]
#[timeout("2m")]
async fn native_tool_secret_permissions_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent_secret::{
        AgentSecretId, AgentSecretRevision, CanonicalAgentSecretPath,
    };
    use golem_common::model::oplog::payload::types::SerializableToolError;
    use golem_common::schema::{NamedFieldType, SecretValuePayload};
    use golem_service_base::model::agent_secret::AgentSecret;

    for denied in [false, true] {
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::default());
        let secret_id = AgentSecretId::new();
        let path = vec!["nativeSecret".to_string()];
        environment_state.set_agent_secret(AgentSecret {
            owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
            destinations: vec![],
            id: secret_id,
            environment_id: context.default_environment_id,
            path: CanonicalAgentSecretPath(path.clone()),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String("not-revealed".to_string())),
        });
        let overrides = TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .update_agent_provision_config("ToolStreamingCaller", |config| {
                if denied {
                    config.initial_permissions.lower_bound.negative.push(
                        golem_common::model::card::parse_polymorphic_permission(
                            "secret(?env) @ * : hold : nativeSecret",
                        )
                        .unwrap(),
                    );
                }
            })
            .store()
            .await?;
        let metadata = extract_component_metadata(
            &deps
                .component_directory
                .join(format!("{}.wasm", provider.wasm_name)),
            false,
            true,
        )
        .await?;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(
                rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                    .bound_to("ToolStreamingCaller")
                    .build(),
            ),
        );
        let agent = agent_key!("ToolStreamingCaller", "native-secret");
        let worker_id = executor
            .start_agent(&caller_component.id, agent.clone())
            .await?;
        let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
        // This is trusted executor ingress: the reference names a provisioned, versioned secret,
        // rather than accepting a capability supplied as public JSON.
        let secret = SchemaValue::Secret(SecretValuePayload {
            secret_id: secret_id.0,
            config_key: Some(path),
            version: 0,
            resolved_at: jiff::Timestamp::now(),
            category: None,
        });
        for fail in [false, true] {
            let input = TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(vec![
                    NamedFieldType {
                        name: "value".to_string(),
                        body: SchemaType::secret(Default::default()),
                        metadata: Default::default(),
                    },
                    NamedFieldType {
                        name: "fail".to_string(),
                        body: SchemaType::bool(),
                        metadata: Default::default(),
                    },
                ])),
                SchemaValue::Record {
                    fields: vec![secret.clone(), SchemaValue::Bool(fail)],
                },
            );
            let output = executor
                .invoke_external_tool(
                    &worker_id.agent_id,
                    fingerprint,
                    IdempotencyKey::fresh(),
                    ToolName::try_from("streaming").unwrap(),
                    vec!["echo-secret".to_string()],
                    input,
                    InvocationContextStack::fresh(),
                    callers::account(context.account_id),
                    None,
                )
                .await;
            if denied {
                assert!(matches!(output, Err(golem_service_base::error::worker_executor::WorkerExecutorError::PermissionDenied { .. })));
                break;
            }
            match output?.result {
                AgentInvocationResult::ExternalTool { result: Ok(result) } if !fail => {
                    assert_eq!(result.result.unwrap().value(), &secret);
                }
                AgentInvocationResult::ExternalTool {
                    result: Err(SerializableToolRpcError::RemoteToolError(error)),
                } if fail => assert!(matches!(
                    error.as_ref(),
                    SerializableToolError::CustomError(_)
                )),
                other => anyhow::bail!(
                    "unexpected secret tool result: {:?}",
                    other.redacted_debug()
                ),
            }
        }
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        if denied {
            assert!(!oplog.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::entity::invoke"
                        || params.function_name == "golem::tool::internal::response-secret-hold-admission"
            )));
            continue;
        }
        assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Start(params)
            if params.function_name == "golem::tool::internal::response-secret-hold-admission"
    )).count(), 2);

        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            None,
        );
        drop(executor);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let after: String = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent,
                "record_native_order",
                data_value!("R"),
            )
            .await?
            .into_typed()?;
        assert_eq!(after, "R");
        let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(replayed.iter().filter(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Start(params)
            if params.function_name == "golem::tool::internal::response-secret-hold-admission"
    )).count(), 2);
        assert_eq!(environment_state.agent_secret_revision_calls(), 0);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn accepted_unread_tool_output_survives_cancellation_and_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.retry.max_attempts = 0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    for (acknowledged, crash, markerless_crash, storage_failure) in [
        (true, false, false, false),
        (true, true, false, false),
        (false, false, false, false),
        (false, true, false, false),
        (false, true, true, false),
        (false, false, false, true),
    ] {
        let agent = agent_key!(
            "ToolStreamingCaller",
            format!("accepted-unread-{acknowledged}-{crash}-{markerless_crash}-{storage_failure}")
        );
        let worker = executor
            .start_agent_with(
                &caller_component.id,
                agent.clone(),
                checkpoints.agent_env("CALLER"),
                Vec::new(),
            )
            .await?;
        let loads = executor.instance_load_count(&worker.agent_id);
        let write_start_gate = markerless_crash.then(|| {
            executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "tool-output-writer::write",
                ReplayAdmissionStage::BeforeLiveStart,
            )
        });
        let mut acceptance = (!acknowledged && !storage_failure).then(|| {
            executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "tool-output-writer::write",
                ReplayAdmissionStage::AfterToolOutputAccepted,
            )
        });
        let mut failure_gate = storage_failure.then(|| {
            executor.gate_next_oplog_function_end(
                &worker.agent_id,
                golem_common::model::oplog::host_functions::HostFunctionName::GolemToolOutputWrite,
                true,
            )
        });
        let invocation = executor.invoke_and_await_agent(
            &caller_component,
            &agent,
            "recover_accepted_unread_output",
            data_value!(storage_failure),
        );
        tokio::pin!(invocation);
        let synchronize = async {
            let before = checkpoints.reach("unread-before-cancel").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &before).await?;
            if let Some(mut write_start_gate) = write_start_gate {
                // The checkpoint commit must not incidentally persist the output write.
                tokio::time::timeout(Duration::from_secs(30), write_start_gate.entered()).await?;
                write_start_gate.release();
            }
            if let Some((entered, _)) = failure_gate.as_mut() {
                tokio::time::timeout(Duration::from_secs(30), entered).await??;
                executor
                    .complete_promise(
                        &executor.context.default_environment_id,
                        &executor.promise_id(&worker, before.oplog_index).await?,
                        Vec::new(),
                    )
                    .await?;
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        executor.commit_oplog(&worker.agent_id).await?;
                        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                        if entries.iter().any(|entry| matches!(&entry.entry,
                            PublicOplogEntry::Log(log) if log.message.contains("pending-output-write-dropped")
                        )) {
                            break Ok::<(), anyhow::Error>(());
                        }
                        tokio::task::yield_now().await;
                    }
                }).await??;
                return Ok(None);
            }
            let accepted = if let Some(acceptance) = acceptance.as_mut() {
                tokio::time::timeout(Duration::from_secs(30), acceptance.entered()).await?;
                None
            } else {
                Some(
                    tokio::time::timeout(Duration::from_secs(30), async {
                        loop {
                            executor.commit_oplog(&worker.agent_id).await?;
                            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                            if let Some(index) = entries.iter().find_map(|entry| {
                                matches!(&entry.entry, PublicOplogEntry::Log(log)
                            if log.message.contains("accepted-unread-marker"))
                                .then_some(entry.oplog_index)
                            }) {
                                return Ok::<_, anyhow::Error>(index);
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await??,
                )
            };
            if markerless_crash {
                // Acceptance appends the local write but does not commit it to storage.
                executor.commit_oplog(&worker.agent_id).await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let write = entries
                    .iter()
                    .find_map(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start)
                            if start.function_name
                                == "golem::tool::streams::tool-output-writer::write" =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    })
                    .expect("accepted write before markerless crash");
                assert!(entries.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == write)
                }));
                assert!(
                    !entries.iter().any(|entry| match &entry.entry {
                        PublicOplogEntry::CompletionDelivered(marker) =>
                            marker.start_index == write,
                        PublicOplogEntry::CompletionDiscarded(marker) =>
                            marker.start_index == write,
                        _ => false,
                    }),
                    "the first crash must retain an End with no acknowledgment marker"
                );
                executor.simulated_crash(&worker).await?;
            }
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, before.oplog_index).await?,
                    Vec::new(),
                )
                .await?;
            let after = checkpoints.reach("unread-after-cancel").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &after).await?;
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let entity_start = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name == "golem::entity::invoke" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .expect("tool entity Start");
            let cancelled = entries.iter().find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel) if cancel.start_index == entity_start)
                    .then_some(entry.oplog_index)
            }).expect("tool cancellation before unread-output gate");
            assert!(
                accepted.is_none_or(|accepted| accepted < cancelled)
                    && cancelled < after.oplog_index
            );
            if !acknowledged && !markerless_crash {
                assert!(
                    !entries.iter().any(|entry| {
                        matches!(&entry.entry, PublicOplogEntry::Log(log)
                        if log.message.contains("accepted-unread-marker"))
                    }),
                    "the provider must not observe the accepted write acknowledgment"
                );
            }
            let write_start = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name
                            == "golem::tool::streams::tool-output-writer::write" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .expect("accepted output has a metadata-only write Start");
            let write_end = entries.iter().find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == write_start)
                    .then_some(entry.oplog_index)
            }).expect("accepted output has a successful write End");
            assert!(write_start < write_end && write_end < cancelled);
            assert!(!entries.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel) if cancel.start_index == write_start)
            }), "cancelling the acknowledgment must not cancel the accepted write");
            let delivered = entries.iter().filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == write_start)
            }).count();
            let discarded = entries.iter().filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::CompletionDiscarded(marker) if marker.start_index == write_start)
            }).count();
            if markerless_crash {
                // After the replay tail, delivery can race the caller's new cancellation.
                assert!(delivered + discarded <= 1);
            } else {
                assert_eq!(
                    (delivered, discarded),
                    if acknowledged { (1, 0) } else { (0, 1) },
                    "the write must retain its exact acknowledgment disposition"
                );
            }
            eprintln!(
                "accepted-unread acknowledged={acknowledged} crash={crash} markerless_crash={markerless_crash}: accepted log {accepted:?}, entity Start {entity_start}, cancellation {cancelled}, unread promise {}",
                after.oplog_index
            );
            if crash {
                let mut regeneration = executor.gate_next_replay_access_admission(
                    &worker.agent_id,
                    "tool-output-writer::write",
                    ReplayAdmissionStage::BeforeScope,
                );
                executor.simulated_crash(&worker).await?;
                tokio::time::timeout(Duration::from_secs(30), regeneration.entered()).await?;
                // The completed entity cancellation must retain output obligations even
                // before the producer claims its historical write.
                if acknowledged {
                    tokio::time::timeout(
                        Duration::from_secs(30),
                        executor.simulated_crash(&worker),
                    )
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("crash during regeneration did not finish: {error}")
                    })??;
                }
                regeneration.release();
            }
            Ok::<_, anyhow::Error>(Some(executor.promise_id(&worker, after.oplog_index).await?))
        };
        let after = tokio::select! {
            result = invocation.as_mut() => panic!("invocation settled before unread checkpoint: {result:?}"),
            checkpoint = synchronize => checkpoint?,
        };
        // Releasing either gate can settle the invocation before the release returns.
        // Only race invocation completion against reaching the checkpoint, not releasing it.
        if let Some(after) = after {
            executor
                .complete_promise(&executor.context.default_environment_id, &after, Vec::new())
                .await?;
        }
        if let Some((_, release)) = failure_gate {
            release
                .send(())
                .expect("output End receipt remains owned after guest cancellation");
        }
        let result = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut()).await?;
        if storage_failure {
            let error = result.expect_err("failed output persistence must fail the owner");
            assert!(
                format!("{error:?}").contains("injected End append failure"),
                "{error:?}"
            );
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let write = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name
                            == "golem::tool::streams::tool-output-writer::write" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .expect("failed output write Start");
            assert!(
                !entries.iter().any(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => end.start_index == write,
                    PublicOplogEntry::Cancelled(cancel) => cancel.start_index == write,
                    PublicOplogEntry::CompletionDelivered(marker) => marker.start_index == write,
                    PublicOplogEntry::CompletionDiscarded(marker) => marker.start_index == write,
                    PublicOplogEntry::Log(log) => log.message.contains("accepted-unread-marker"),
                    _ => false,
                }),
                "failed acceptance must neither acknowledge output nor fabricate a terminal"
            );
            executor.delete_worker(&worker).await?;
            continue;
        }
        let output = result?.into_typed::<Vec<u8>>()?;
        assert_eq!(output, b"marker:");
        let reloaded = executor.instance_load_count(&worker.agent_id);
        if crash {
            assert!(reloaded > loads, "crash must reload the owner instance");
        }
        if markerless_crash {
            assert!(
                reloaded >= loads + 2,
                "both crashes must reconstruct the owner instance"
            );
        }
        eprintln!(
            "accepted-unread acknowledged={acknowledged} crash={crash} markerless_crash={markerless_crash}: bytes {output:?}, instance loads {loads} -> {reloaded}"
        );
        let settled = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            settled
                .iter()
                .filter(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::tool::streams::tool-output-writer::write")
                })
                .count(),
            1,
            "reconstruction must not append a second write"
        );
        if !acknowledged && !markerless_crash {
            assert!(
                !settled.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Log(log)
                    if log.message.contains("accepted-unread-marker"))
                }),
                "reconstruction must not deliver a discarded acknowledgment"
            );
        }
        let starts = settled
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::entity::invoke" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            starts.len(),
            1,
            "reconstruction must not dispatch another tool invocation"
        );
        assert_eq!(settled.iter().filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel) if cancel.start_index == starts[0])
        }).count(), 1, "the tool invocation must have exactly one cancellation terminal");
        let controls = settled
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::ToolAttachmentControl(control) => {
                    Some((entry.oplog_index, control))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            !controls.is_empty(),
            "attachment cancellation must have durable provenance"
        );
        for (position, (index, control)) in controls.iter().enumerate() {
            assert!(
                controls[..position]
                    .iter()
                    .all(|(_, previous)| previous.attachment != control.attachment),
                "reconstruction must not select attachment cancellation twice"
            );
            assert!(
                settled.iter().any(|entry| {
                    entry.oplog_index > *index
                        && matches!(&entry.entry,
                    PublicOplogEntry::Cancelled(cancel) if cancel.start_index == starts[0])
                }),
                "attachment closure must precede entity cancellation"
            );
        }
        assert!(
            !settled.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == starts[0])
            }),
            "a cancelled tool invocation must not also finish successfully"
        );
        executor.delete_worker(&worker).await?;
    }
    drop(checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn accepted_uncommitted_tool_output_is_regenerated_after_executor_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(|config| {
            config.retry.max_attempts = 0;
            config.oplog.max_operations_before_commit = u64::MAX;
            config.suspend.wait_suspend_grace = Duration::from_secs(600);
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!("ToolStreamingCaller", "accepted-uncommitted");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let mut write_start = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "tool-output-writer::write",
        ReplayAdmissionStage::BeforeLiveStart,
    );
    let mut accepted = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "tool-output-writer::write",
        ReplayAdmissionStage::AfterToolOutputAccepted,
    );
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "recover_accepted_unread_output",
            data_value!(false),
        )
        .await?;
    let before = checkpoints.reach("unread-before-cancel").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &before).await?;
    let before_promise = executor.promise_id(&worker, before.oplog_index).await?;
    tokio::time::timeout(Duration::from_secs(30), write_start.entered()).await?;
    let committed = executor.stored_oplog(&worker.agent_id).await;
    write_start.release();
    tokio::time::timeout(Duration::from_secs(30), accepted.entered()).await?;
    assert_eq!(
        executor.stored_oplog(&worker.agent_id).await,
        committed,
        "acceptance must leave the output write buffered, not persisted"
    );
    assert!(!committed.iter().any(|entry| matches!(entry,
        golem_common::model::oplog::OplogEntry::Start { function_name, .. }
            if *function_name == golem_common::model::oplog::host_functions::HostFunctionName::GolemToolOutputWrite
    )), "the checkpoint helper must not commit the output write");

    // Restart interrupts can commit the buffered suffix; executor loss must discard it instead.
    drop(executor);
    context.wait_for_shut_down_executors().await?;
    assert_eq!(
        golem_worker_executor_test_utils::agent_oplog_length(deps, &context, &worker).await?,
        committed.len() as u64,
        "teardown must not persist the buffered output write"
    );

    let executor = start_with_overrides(deps, &context, overrides()).await?;
    executor.resume(&worker, true).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if executor.worker_is_loaded(&worker).await {
                executor.commit_oplog(&worker.agent_id).await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                if entries.iter().any(|entry| {
                    matches!(&entry.entry,
                        PublicOplogEntry::Log(log) if log.message.contains("accepted-unread-marker")
                    )
                }) {
                    return Ok::<(), anyhow::Error>(());
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &before_promise,
            Vec::new(),
        )
        .await?;
    let after = checkpoints.reach("unread-after-cancel").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &after).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor.promise_id(&worker, after.oplog_index).await?,
            Vec::new(),
        )
        .await?;
    let output = executor
        .invoke_and_await_agent_with_key(
            &caller_component,
            &agent,
            &key,
            "recover_accepted_unread_output",
            data_value!(false),
        )
        .await?
        .into_typed::<Vec<u8>>()?;
    assert_eq!(output, b"marker:");
    assert!(
        checkpoints.try_next().is_none(),
        "reconstruction must not repeat checkpoint HTTP effects"
    );
    let settled = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let writes = settled
        .iter()
        .filter_map(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::tool::streams::tool-output-writer::write"
            )
            .then_some(entry.oplog_index)
        })
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 1, "only the regenerated write must survive");
    let write = writes[0];
    assert_eq!(
        settled
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::End(end) if end.start_index == write
            ))
            .count(),
        1,
        "the regenerated write must finish once"
    );
    assert_eq!(
        settled
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == write
            ))
            .count(),
        1,
        "the regenerated write acknowledgment must be delivered once"
    );
    assert!(
        !settled.iter().any(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancel) => cancel.start_index == write,
            PublicOplogEntry::CompletionDiscarded(marker) => marker.start_index == write,
            _ => false,
        }),
        "cancellation must not replace the acknowledged write"
    );
    assert_eq!(
        settled
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::Log(log) if log.message.contains("accepted-unread-marker")
            ))
            .count(),
        1,
        "the provider must observe the write acknowledgment once"
    );
    executor.delete_worker(&worker).await?;
    drop(checkpoints);
    Ok(())
}

/// How the client closes the stdin of an external tool call.
#[derive(Clone)]
enum StdinClose {
    Cancel,
    End,
    Terminal(StreamTerminal),
}

/// What `streaming run` writes to stdout first in the modes that these tests use.
const RUN_MARKER: &[u8] = b"marker:";

/// An external tool call whose body runs: its marker arrived on stdout, and the client holds
/// its stdin open.
struct RunningExternalToolCall {
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    worker_id: golem_common::model::OwnedAgentId,
    sender: tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    responses: tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    accepted: golem_api_grpc::proto::golem::worker::InvocationAccepted,
    stdout: Vec<u8>,
}

/// An external tool call that ended with a success, with what a test needs to go on with its
/// agent.
struct EndedExternalToolCall {
    stdout_after_marker: String,
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    worker_id: golem_common::model::OwnedAgentId,
}

/// Starts `streaming run` in `mode` from outside the agent, with stdin and stdout attached.
async fn start_external_streaming_run(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &golem_common::model::AgentId,
    mode: &str,
) -> anyhow::Result<(
    tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    golem_api_grpc::proto::golem::worker::InvocationAccepted,
)> {
    start_external_run_of(executor, context, worker_id, "streaming", mode).await
}

/// Starts the command `run` of the tool `tool` in `mode` from outside the agent, with stdin and
/// stdout attached.
async fn start_external_run_of(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &golem_common::model::AgentId,
    tool: &str,
    mode: &str,
) -> anyhow::Result<(
    tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    golem_api_grpc::proto::golem::worker::InvocationAccepted,
)> {
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "mode".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String(mode.to_string())],
        },
    );
    start_external_tool_command(executor, context, worker_id, tool, "run", input).await
}

async fn start_external_tool_command(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &golem_common::model::AgentId,
    tool: &str,
    command: &str,
    input: TypedSchemaValue,
) -> anyhow::Result<(
    tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    golem_api_grpc::proto::golem::worker::InvocationAccepted,
)> {
    use golem_api_grpc::proto::golem::worker::{
        ExternalToolInvocation, InvocationRequest, InvocationStart, invocation_request,
        invocation_response,
    };
    let metadata = executor
        .get_worker_metadata(&OwnedAgentId::new(
            executor.context.default_environment_id,
            worker_id,
        ))
        .await?;
    let key = IdempotencyKey::fresh();
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                target: Some(id_target(&OwnedAgentId::new(
                    context.default_environment_id,
                    worker_id,
                ))),
                idempotency_key: Some(key.clone().into()),
                auth_ctx: Some(executor.auth_ctx().into()),
                caller: Some(callers::account(context.account_id).into()),
                environment_id: Some(context.default_environment_id.into()),
                component_owner_account_id: Some(context.account_id.into()),
                expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                external_tool: Some(ExternalToolInvocation {
                    tool_name: tool.to_string(),
                    command_path: vec![command.to_string()],
                    input: Some(input.try_into().map_err(anyhow::Error::msg)?),
                    stdin: true,
                    stdout: true,
                    stderr: false,
                    fresh_owner: false,
                    expected_deployment_revision: None,
                }),
                request_key: Some(
                    golem_common::model::InvocationRequestKey::external(
                        executor.auth_ctx().idempotency_scope(),
                        Some(&key),
                    )
                    .into(),
                ),
                ..Default::default()
            })),
        })
        .await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let acceptance = responses.message().await?.expect("session acceptance");
    let Some(invocation_response::Response::Accepted(accepted)) = acceptance.response else {
        anyhow::bail!("the session was not accepted: {acceptance:?}");
    };
    Ok((sender, responses, accepted))
}

async fn local_stream_id_of_external_role(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    role: golem_api_grpc::proto::golem::worker::ToolByteStreamRole,
) -> anyhow::Result<golem_common::model::durable_stream::LocalStreamId> {
    use golem_common::model::durable_stream::{LocalStreamId, StreamId};
    use golem_worker_executor::durable_host::durable_session::durable_stream_mapping_from_proto;

    let mapping = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(role as i32))
        .expect("accepted tool stream role");
    let handle = durable_stream_mapping_from_proto(mapping.clone())
        .map_err(anyhow::Error::msg)?
        .handle;
    assert_eq!(&handle.producer, worker_id);
    let mut matching = Vec::new();
    for entry in executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            OplogIndex::INITIAL,
        )
        .await?
    {
        if matches!(entry.entry, PublicOplogEntry::StreamRegistered(_))
            && StreamId::derive(
                handle.producer_environment_id,
                &handle.producer,
                handle.expected_producer_fingerprint,
                entry.oplog_index,
            ) == handle.stream_id
        {
            matching.push(LocalStreamId(entry.oplog_index));
        }
    }
    assert_eq!(
        matching.len(),
        1,
        "the accepted role must identify one local registration"
    );
    Ok(matching[0])
}

/// The request with which the client closes the stdin of an accepted external tool call.
fn stdin_close_request(
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    close: StdinClose,
) -> golem_api_grpc::proto::golem::worker::InvocationRequest {
    use golem_api_grpc::proto::golem::worker::{
        InvocationRequest, StreamDirection, StreamEnd, StreamTerminalAuthor as ProtoTerminalAuthor,
        ToolByteStreamRole, invocation_request,
    };
    let stdin = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("stdin role");
    let transport_stream_id = stdin.transport_stream_id;
    let durable_stream_id = stdin.handle.as_ref().unwrap().stream_id;
    let terminal = match close {
        StdinClose::Cancel => StreamTerminal::Failed(StreamError::Interrupted(
            "stream producer cancelled".to_string(),
        )),
        StdinClose::End => StreamTerminal::Finished,
        StdinClose::Terminal(terminal) => terminal,
    };
    InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id,
            producer_sequence: 0,
            direction: StreamDirection::Input as i32,
            authored_by: ProtoTerminalAuthor::Guest as i32,
            outcome: Some(terminal.try_into().expect("stdin terminal")),
            durable_stream_id,
            epoch: accepted.epoch,
            durable_offset: Vec::new(),
        })),
    }
}

/// Reads the responses of an external tool call to their end and returns the rest of its
/// stdout. Fails unless the tool returned a success and the session finished with a success.
/// `awaited` names the end of the call in the error of the time limit.
async fn stdout_of_a_successful_run(
    responses: &mut tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    awaited: &str,
) -> anyhow::Result<Vec<u8>> {
    stdout_of_a_successful_run_with_terminal(responses, awaited, None).await
}

async fn stdout_of_a_successful_run_with_terminal(
    responses: &mut tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    awaited: &str,
    expected_terminal: Option<(u64, StreamTerminal)>,
) -> anyhow::Result<Vec<u8>> {
    use golem_api_grpc::proto::golem::worker::{
        StreamDirection, StreamTerminalAuthor, invocation_response, invocation_session_completion,
        invocation_session_result,
    };
    use golem_common::model::oplog::PublicExternalToolResult;
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut stdout = Vec::new();
        let mut succeeded = false;
        let mut finished = false;
        let mut terminal_seen = false;
        while let Some(response) = responses.message().await? {
            match response.response {
                Some(invocation_response::Response::OutputItem(item)) => {
                    if let Some((stream_id, _)) = &expected_terminal {
                        assert_eq!(item.transport_stream_id, *stream_id);
                        assert!(!terminal_seen, "stdout bytes followed its terminal");
                    }
                    stdout.extend(item.packed_u8);
                }
                Some(invocation_response::Response::StreamEnd(end))
                    if end.direction == StreamDirection::Output as i32 =>
                {
                    if let Some((stream_id, terminal)) = &expected_terminal {
                        assert_eq!(end.transport_stream_id, *stream_id);
                        assert!(!terminal_seen, "stdout has more than one terminal");
                        assert_eq!(end.authored_by, StreamTerminalAuthor::Host as i32);
                        assert_eq!(end.direction, StreamDirection::Output as i32);
                        assert_eq!(
                            end.producer_sequence,
                            RUN_MARKER.len() as u64 + stdout.len() as u64
                        );
                        assert_eq!(
                            StreamTerminal::try_from(end.outcome.expect("stdout terminal"))
                                .map_err(anyhow::Error::msg)?,
                            *terminal,
                        );
                        terminal_seen = true;
                    }
                }
                Some(invocation_response::Response::Result(result)) => {
                    let Some(invocation_session_result::Result::ToolResult(result)) = result.result
                    else {
                        anyhow::bail!("the session returned a non-tool result");
                    };
                    let result: PublicExternalToolResult =
                        result.try_into().map_err(anyhow::Error::msg)?;
                    anyhow::ensure!(
                        matches!(result, PublicExternalToolResult::Success(_)),
                        "the tool call failed: {result:?}"
                    );
                    succeeded = true;
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    anyhow::ensure!(
                        matches!(
                            completion.outcome,
                            Some(invocation_session_completion::Outcome::Success(_))
                        ),
                        "the session failed: {completion:?}"
                    );
                    finished = true;
                }
                _ => {}
            }
        }
        anyhow::ensure!(succeeded, "the session ended without a tool result");
        anyhow::ensure!(finished, "the session ended without its completion");
        anyhow::ensure!(
            expected_terminal.is_none() || terminal_seen,
            "the session ended without the typed stdout terminal"
        );
        Ok(stdout)
    })
    .await
    .map_err(|_| anyhow::anyhow!("waited 60 s for {awaited}"))?
}

/// Starts an executor and a new agent that has the `streaming` tool.
async fn start_an_agent_with_the_streaming_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    name: &str,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<(
    TestContext,
    Arc<TestEnvironmentStateService>,
    TestWorkerExecutor,
    golem_common::model::OwnedAgentId,
)> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..overrides
        },
    )
    .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    // The tool may use the files of the agent, as bash may. Only a call from outside gives such
    // a tool a live stdin: an agent's call hands the stdin over when it has ended.
    for bindings in deployment.tool_bindings.values_mut() {
        bindings
            .get_mut(&ToolName::try_from("streaming").unwrap())
            .unwrap()
            .filesystem_access = ToolFilesystemAccess::Allowed;
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let worker_id = executor
        .start_agent(
            &caller_component.id,
            agent_key!("ToolStreamingCaller", name),
        )
        .await?;
    Ok((context, environment_state, executor, worker_id))
}

/// Starts `streaming run` in `mode` from outside a new agent and waits for the marker on
/// stdout: the tool body runs, and the client holds its stdin open.
async fn start_an_external_tool_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    mode: &str,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<RunningExternalToolCall> {
    use golem_api_grpc::proto::golem::worker::invocation_response;
    let (context, environment_state, executor, worker_id) = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        &format!("external-{mode}"),
        overrides,
    )
    .await?;
    let (sender, mut responses, accepted) =
        start_external_streaming_run(&executor, &context, &worker_id.agent_id, mode).await?;
    let mut stdout = Vec::new();
    tokio::time::timeout(Duration::from_secs(60), async {
        while stdout.len() < RUN_MARKER.len() {
            match responses.message().await?.map(|response| response.response) {
                Some(Some(invocation_response::Response::OutputItem(item))) => {
                    stdout.extend(item.packed_u8);
                }
                other => anyhow::bail!("expected the marker on stdout, got {other:?}"),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("waited 60 s for the marker on stdout"))??;
    anyhow::ensure!(
        stdout == RUN_MARKER,
        "expected the marker on stdout, got {stdout:?}"
    );
    Ok(RunningExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        sender,
        responses,
        accepted,
        stdout,
    })
}

/// The client closes the stdin of a running external tool call, and the call must end with a
/// success. What the tool wrote to stdout after the marker says how its stdin ended.
async fn close_the_stdin_of_an_external_tool_call(
    call: RunningExternalToolCall,
    close: StdinClose,
) -> anyhow::Result<EndedExternalToolCall> {
    let RunningExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        sender,
        mut responses,
        accepted,
        mut stdout,
    } = call;
    sender.send(stdin_close_request(&accepted, close)).await?;
    stdout.extend(
        stdout_of_a_successful_run(
            &mut responses,
            "the end of the call after its stdin was closed",
        )
        .await?,
    );
    Ok(EndedExternalToolCall {
        stdout_after_marker: String::from_utf8_lossy(&stdout[RUN_MARKER.len()..]).into_owned(),
        context,
        environment_state,
        executor,
        worker_id,
    })
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn stdin_cancel_reaches_a_tool_that_computes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-spin",
        Default::default(),
    )
    .await?;
    // The body computes for a while before the client cancels.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::Cancel).await?;
    assert_eq!(
        ended.stdout_after_marker,
        "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn stdin_cancel_reaches_a_tool_that_waits_on_a_long_clock(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-clock",
        TestExecutorOverrides {
            // The interval of `long_clock_through_tool_entity_suspends_and_reconstructs_owner`,
            // where the owner of a tool that waits on a clock is suspended.
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    // A client's open stdin keeps the owner in memory, so the cancel reaches a tool that was
    // never unloaded.
    let owned = OwnedAgentId::new(
        call.context.default_environment_id,
        &call.worker_id.agent_id,
    );
    let loads = call.executor.instance_load_count(&call.worker_id.agent_id);
    let held_open = std::time::Instant::now();
    while held_open.elapsed() < Duration::from_secs(3) {
        assert!(
            call.executor.worker_is_loaded(&owned).await,
            "the owner was unloaded while a client held the stdin of its tool call open"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        call.executor
            .get_oplog(&owned, OplogIndex::INITIAL)
            .await?
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "the owner was suspended while a client held the stdin of its tool call open"
    );
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::Cancel).await?;
    assert_eq!(
        ended.stdout_after_marker,
        "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")"
    );
    assert_eq!(
        ended
            .executor
            .instance_load_count(&ended.worker_id.agent_id),
        loads
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_clean_end_of_stdin_stays_a_clean_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-spin",
        Default::default(),
    )
    .await?;
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::End).await?;
    assert_eq!(ended.stdout_after_marker, "stdin-eof");
    Ok(())
}

/// Covers a tool body that makes no other host call while it reads its stdin.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_cancelled_stdin_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::ToolByteStreamRole;
    use golem_common::model::durable_stream::{
        StreamTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
    };
    use golem_schema::schema::IntoTypedSchemaValue;

    let typed_failure = (917u64, "producer rejected".to_string()).into_typed_schema_value()?;
    let typed_message = format!("{typed_failure:?}");
    for (terminal, expected_stdout) in [
        (
            StreamTerminal::Failed(StreamError::Cancelled),
            "stdin-cancelled".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::Abandoned),
            "stdin-failed:ByteStreamFailure::Abandoned".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::ResourceExhausted("input limit".into())),
            "stdin-failed:ByteStreamFailure::ResourceExhausted".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::Trapped("producer trapped".into())),
            "stdin-failed:ByteStreamFailure::Failed(\"producer trapped\")".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::Failed(Box::new(typed_failure))),
            format!("stdin-failed:ByteStreamFailure::Failed({typed_message:?})"),
        ),
        (
            StreamTerminal::Failed(StreamError::Interrupted("stream producer cancelled".into())),
            "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")".to_string(),
        ),
        (StreamTerminal::Finished, "stdin-eof".to_string()),
    ] {
        let call = start_an_external_tool_call(
            last_unique_id,
            deps,
            provider,
            caller,
            "stdin-or-spin",
            Default::default(),
        )
        .await?;
        let stdin_id = local_stream_id_of_external_role(
            &call.executor,
            &call.worker_id.agent_id,
            &call.accepted,
            ToolByteStreamRole::Stdin,
        )
        .await?;
        let ended =
            close_the_stdin_of_an_external_tool_call(call, StdinClose::Terminal(terminal.clone()))
                .await?;
        assert_eq!(ended.stdout_after_marker, expected_stdout, "{terminal:?}");
        let mut matching = Vec::new();
        for entry in ended
            .executor
            .get_oplog(&ended.worker_id, OplogIndex::INITIAL)
            .await?
        {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                if record.stream_id == stdin_id {
                    matching.push(record);
                }
            }
        }
        assert_eq!(
            matching.len(),
            1,
            "the original stdin terminal: {terminal:?}"
        );
        assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Guest);
        assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
        assert_eq!(matching[0].sequence, 0);
        assert_eq!(matching[0].terminal, terminal);
        the_agent_answers_after_a_restart(deps, ended, Default::default()).await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn external_tool_stdout_failures_are_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::ToolByteStreamRole;
    use golem_common::model::durable_stream::{
        StreamTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
    };

    for (mode, error) in [
        (
            "explicit-stdout-cancelled",
            StreamError::Interrupted("tool output cancelled".into()),
        ),
        ("explicit-stdout-abandoned", StreamError::Abandoned),
        (
            "explicit-stdout-resource-exhausted",
            StreamError::ResourceExhausted("tool output attachment limit".into()),
        ),
        (
            "explicit-stdout-failure",
            StreamError::Interrupted("stream producer failed".into()),
        ),
    ] {
        let call = start_an_external_tool_call(
            last_unique_id,
            deps,
            provider,
            caller,
            mode,
            Default::default(),
        )
        .await?;
        let durable_stdout_id = local_stream_id_of_external_role(
            &call.executor,
            &call.worker_id.agent_id,
            &call.accepted,
            ToolByteStreamRole::Stdout,
        )
        .await?;
        let RunningExternalToolCall {
            context,
            environment_state,
            executor,
            worker_id,
            sender,
            mut responses,
            accepted,
            mut stdout,
        } = call;
        let stdout_id = accepted
            .stream_mappings
            .iter()
            .find(|mapping| {
                mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdout as i32)
            })
            .expect("stdout role")
            .transport_stream_id;
        let terminal = StreamTerminal::Failed(error);
        stdout.extend(
            stdout_of_a_successful_run_with_terminal(
                &mut responses,
                mode,
                Some((stdout_id, terminal.clone())),
            )
            .await?,
        );
        assert_eq!(stdout, RUN_MARKER, "{mode}");
        let mut matching = Vec::new();
        for entry in executor.get_oplog(&worker_id, OplogIndex::INITIAL).await? {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                if record.stream_id == durable_stdout_id {
                    matching.push(record);
                }
            }
        }
        assert_eq!(matching.len(), 1, "the original stdout terminal: {mode}");
        assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Host);
        assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
        assert_eq!(matching[0].sequence, RUN_MARKER.len() as u64);
        assert_eq!(matching[0].terminal, terminal);
        drop(sender);
        drop(responses);
        the_agent_answers_after_a_restart(
            deps,
            EndedExternalToolCall {
                stdout_after_marker: String::new(),
                context,
                environment_state,
                executor,
                worker_id,
            },
            Default::default(),
        )
        .await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn external_tool_stdout_attachment_limit_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::{
        StreamDirection, StreamTerminalAuthor as ProtoTerminalAuthor, ToolByteStreamRole,
        invocation_response, invocation_session_completion, invocation_session_result,
    };
    use golem_common::model::durable_stream::{
        StreamTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
    };
    use golem_common::model::oplog::PublicExternalToolResult;

    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_tool_attachment_bytes = 64;
            config.retry.max_attempts = 0;
        })),
        ..Default::default()
    };
    let (context, environment_state, executor, worker_id) = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        "external-stdout-attachment-limit",
        overrides.clone(),
    )
    .await?;
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "path".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String(
                "stdout-over:/external-stdout-limit.bin".to_string(),
            )],
        },
    );
    let (sender, mut responses, accepted) = start_external_tool_command(
        &executor,
        &context,
        &worker_id.agent_id,
        "capable-streaming",
        "run-capable",
        input,
    )
    .await?;
    let durable_stdout_id = local_stream_id_of_external_role(
        &executor,
        &worker_id.agent_id,
        &accepted,
        ToolByteStreamRole::Stdout,
    )
    .await?;
    let stdout_id = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdout as i32))
        .expect("stdout role")
        .transport_stream_id;
    sender
        .send(stdin_close_request(&accepted, StdinClose::End))
        .await?;
    let terminal = StreamTerminal::Failed(StreamError::ResourceExhausted(
        "tool output attachment limit".into(),
    ));
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut terminal_seen = false;
        let mut result_seen = false;
        let mut finished = false;
        while let Some(response) = responses.message().await? {
            match response.response {
                Some(invocation_response::Response::OutputItem(item)) => {
                    anyhow::bail!("the rejected stdout write published bytes: {item:?}");
                }
                Some(invocation_response::Response::StreamEnd(end)) => {
                    assert!(!terminal_seen, "stdout must end once");
                    assert_eq!(end.transport_stream_id, stdout_id);
                    assert_eq!(end.authored_by, ProtoTerminalAuthor::Host as i32);
                    assert_eq!(end.direction, StreamDirection::Output as i32);
                    assert_eq!(end.producer_sequence, 0);
                    assert_eq!(
                        StreamTerminal::try_from(end.outcome.expect("stdout terminal"))
                            .map_err(anyhow::Error::msg)?,
                        terminal,
                    );
                    terminal_seen = true;
                }
                Some(invocation_response::Response::Result(result)) => {
                    let Some(invocation_session_result::Result::ToolResult(result)) = result.result
                    else {
                        anyhow::bail!("expected the tool result");
                    };
                    let result: PublicExternalToolResult =
                        result.try_into().map_err(anyhow::Error::msg)?;
                    assert_eq!(
                        result,
                        PublicExternalToolResult::Failure(
                            SerializableToolRpcError::ResourceExhausted(
                                "tool stdout exceeded the attachment byte limit".into(),
                            )
                        ),
                    );
                    result_seen = true;
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    assert!(
                        matches!(
                            completion.outcome,
                            Some(invocation_session_completion::Outcome::Success(_))
                        ),
                        "the tool's quota failure must remain a structured result: {completion:?}"
                    );
                    finished = true;
                }
                _ => {}
            }
        }
        assert!(terminal_seen && result_seen && finished);
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let mut matching = Vec::new();
    for entry in &oplog {
        if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
            let record = StreamTerminalRecord::from_value(params.record.value())
                .map_err(anyhow::Error::msg)?;
            if record.stream_id == durable_stdout_id {
                matching.push(record);
            }
        }
    }
    assert_eq!(
        matching.len(),
        1,
        "the original host-selected stdout terminal"
    );
    assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Host);
    assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
    assert_eq!(matching[0].sequence, 0);
    assert_eq!(matching[0].terminal, terminal);
    drop(sender);
    drop(responses);
    the_agent_answers_after_a_restart(
        deps,
        EndedExternalToolCall {
            stdout_after_marker: String::new(),
            context,
            environment_state,
            executor,
            worker_id,
        },
        overrides,
    )
    .await
}

/// Covers a tool body whose stdin is cancelled while it waits on a clock, with no earlier host
/// call of the body that ended: the wait is dropped at the same place in both runs.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_stdin_cancelled_during_a_single_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-clock",
        Default::default(),
    )
    .await?;
    let cancelled = close_the_stdin_of_an_external_tool_call(call, StdinClose::Cancel).await?;
    assert_eq!(
        cancelled.stdout_after_marker,
        "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")"
    );
    the_agent_answers_after_a_restart(deps, cancelled, Default::default()).await
}

/// Covers a tool body that made host calls while it read its stdin, and read the end of its
/// stdin after some of them ended: a wait that ended, a write, and a wait that was still
/// pending, as a script `sleep 0.5; echo first; sleep 300` stopped with Ctrl+C makes. The body
/// read the end of its stdin after the first wait and the write; its replay must give it the
/// end there, not before the first wait ends. A replay that gives it earlier makes the body
/// drop a wait that ended and never start the pending one, and the agent never answers again.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_stdin_cancelled_after_a_completed_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_stdin_closed_after_a_completed_wait_is_replayed_after_a_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        StdinClose::Cancel,
        "first;stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")",
    )
    .await
}

/// As [`a_stdin_cancelled_after_a_completed_wait_is_replayed_after_a_restart`], with a stdin
/// that ends cleanly instead of being cancelled.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_stdin_ended_after_a_completed_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_stdin_closed_after_a_completed_wait_is_replayed_after_a_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        StdinClose::End,
        "first;stdin-eof",
    )
    .await
}

async fn a_stdin_closed_after_a_completed_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    close: StdinClose,
    expected_stdout_after_marker: &str,
) -> anyhow::Result<()> {
    let mut call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-two-clocks",
        Default::default(),
    )
    .await?;
    // The first wait of the body ended and the body wrote `first;`: it is in its second wait
    // when the client closes the stdin.
    read_stdout_of_an_external_tool_call_until(&mut call, b"first;").await?;
    let closed = close_the_stdin_of_an_external_tool_call(call, close).await?;
    assert_eq!(closed.stdout_after_marker, expected_stdout_after_marker);
    the_agent_answers_after_a_restart(deps, closed, Default::default()).await
}

/// Reads the stdout of a running external tool call until what it wrote after the marker ends
/// with `expected`.
async fn read_stdout_of_an_external_tool_call_until(
    call: &mut RunningExternalToolCall,
    expected: &[u8],
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::invocation_response;
    tokio::time::timeout(Duration::from_secs(60), async {
        while !call.stdout[RUN_MARKER.len()..].ends_with(expected) {
            match call
                .responses
                .message()
                .await?
                .map(|response| response.response)
            {
                Some(Some(invocation_response::Response::OutputItem(item))) => {
                    call.stdout.extend(item.packed_u8);
                }
                other => anyhow::bail!(
                    "expected {} on stdout, got {other:?}",
                    String::from_utf8_lossy(expected)
                ),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "waited 60 s for {} on stdout",
            String::from_utf8_lossy(expected)
        )
    })?
}

/// Restarts the executor of an ended external tool call and calls the agent again. The new
/// executor has no agent in memory: the call loads the agent, and the load replays the ended
/// call from the journals. The replay must neither fail the agent nor leave the new call
/// without an answer.
async fn the_agent_answers_after_a_restart(
    deps: &WorkerExecutorTestDependencies,
    ended: EndedExternalToolCall,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::StreamTerminalRecord;

    let EndedExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        ..
    } = ended;
    let mut terminals_before_restart = Vec::new();
    for entry in executor.get_oplog(&worker_id, OplogIndex::INITIAL).await? {
        if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
            let record = StreamTerminalRecord::from_value(params.record.value())
                .map_err(anyhow::Error::msg)?;
            terminals_before_restart.push((entry.oplog_index, record));
        }
    }
    assert!(
        !terminals_before_restart.is_empty(),
        "the completed tool call must have committed stream terminals before reconstruction"
    );
    drop(executor);

    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state),
            ..overrides
        },
    )
    .await?;
    let (_stdin, mut responses, _) =
        start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
    let next_call =
        stdout_of_a_successful_run(&mut responses, "the end of the call after the restart").await;

    // A replay that failed shows in the agent before it shows in the next call.
    assert_ne!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed,
        "the agent failed after the restart"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_))),
        "the replay of the ended call must not fail"
    );
    next_call?;
    for (index, expected) in terminals_before_restart {
        let mut recovered = Vec::new();
        for entry in &oplog {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                if record.stream_id == expected.stream_id {
                    recovered.push((entry.oplog_index, record));
                }
            }
        }
        assert_eq!(
            recovered,
            vec![(index, expected)],
            "reconstruction must preserve each stream terminal without appending another one"
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_call_that_ends_with_its_stdin_open_leaves_the_agent_usable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (context, environment_state, executor, worker_id) = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        "open-stdin",
        Default::default(),
    )
    .await?;
    let loads = executor.instance_load_count(&worker_id.agent_id);
    // The tool returns without a read of its stdin, and the client never closes that stdin.
    for call in 1..=3 {
        let (_stdin, mut responses, _) =
            start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
        stdout_of_a_successful_run(
            &mut responses,
            &format!("the end of call {call} with an open stdin"),
        )
        .await?;
    }
    assert_eq!(
        executor.instance_load_count(&worker_id.agent_id),
        loads,
        "the agent was restarted between the calls"
    );
    drop(executor);

    // The next call loads the agent on a new executor, and the load replays the three calls.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state),
            ..Default::default()
        },
    )
    .await?;
    let (_stdin, mut responses, _) =
        start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
    let next_call =
        stdout_of_a_successful_run(&mut responses, "the end of the call after the restart").await;

    assert_ne!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed,
        "the agent failed after the restart"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_))),
        "a call that ended with its stdin open must not fail the agent"
    );
    next_call?;
    Ok(())
}

/// call, after `bytes_sent` earlier bytes.
fn stdin_item_request(
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    bytes_sent: u64,
    bytes: &[u8],
) -> golem_api_grpc::proto::golem::worker::InvocationRequest {
    use golem_api_grpc::proto::golem::worker::{
        InputStreamItem, InvocationRequest, ToolByteStreamRole, input_stream_item,
        invocation_request,
    };
    let stdin = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("stdin role");
    InvocationRequest {
        request: Some(invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: stdin.transport_stream_id,
            sequence: bytes_sent,
            payload: Some(input_stream_item::Payload::PackedU8(bytes.to_vec())),
            durable_stream_id: stdin.handle.as_ref().unwrap().stream_id,
            epoch: accepted.epoch,
        })),
    }
}

/// [`stdin_close_request`] for a stdin that the client sent `bytes_sent` bytes to.
fn stdin_close_request_after(
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    close: StdinClose,
    bytes_sent: u64,
) -> golem_api_grpc::proto::golem::worker::InvocationRequest {
    use golem_api_grpc::proto::golem::worker::invocation_request;
    let mut request = stdin_close_request(accepted, close);
    match &mut request.request {
        Some(invocation_request::Request::StreamEnd(end)) => {
            end.producer_sequence = bytes_sent;
        }
        _ => unreachable!("a stdin close is a cancel or an end"),
    }
    request
}

impl RunningExternalToolCall {
    /// Reads the call's stdout until it is `expected`. The body has then written all of it and
    /// still runs.
    async fn read_stdout_until_it_is(&mut self, expected: &str) -> anyhow::Result<()> {
        use golem_api_grpc::proto::golem::worker::invocation_response;
        tokio::time::timeout(Duration::from_secs(60), async {
            while self.stdout.len() < expected.len() {
                match self
                    .responses
                    .message()
                    .await?
                    .map(|response| response.response)
                {
                    Some(Some(invocation_response::Response::OutputItem(item))) => {
                        self.stdout.extend(item.packed_u8);
                    }
                    // The answer to what the client sent to the stdin.
                    Some(Some(invocation_response::Response::InputAck(_))) => {}
                    other => anyhow::bail!("expected {expected:?} on stdout, got {other:?}"),
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("waited 60 s for {expected:?} on stdout"))??;
        anyhow::ensure!(
            self.stdout == expected.as_bytes(),
            "expected {expected:?} on stdout, got {:?}",
            String::from_utf8_lossy(&self.stdout)
        );
        Ok(())
    }

    /// Reads the answers of the call until the session has taken the client's stdin up to the
    /// byte with the number `last`. What the call wrote to its stdout in between is kept.
    async fn wait_until_the_stdin_was_taken(&mut self, last: u64) -> anyhow::Result<()> {
        use golem_api_grpc::proto::golem::worker::invocation_response;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match self
                    .responses
                    .message()
                    .await?
                    .map(|response| response.response)
                {
                    Some(Some(invocation_response::Response::InputAck(ack)))
                        if ack.highest_contiguous_sequence == last =>
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    Some(Some(invocation_response::Response::OutputItem(item))) => {
                        self.stdout.extend(item.packed_u8);
                    }
                    Some(Some(
                        ended @ (invocation_response::Response::Finished(_)
                        | invocation_response::Response::Rejected(_)),
                    )) => anyhow::bail!(
                        "the call ended before it took the stdin of the client: {ended:?}"
                    ),
                    Some(_) => {}
                    None => {
                        anyhow::bail!("the session ended before it took the stdin of the client")
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("waited 30 s for the call to take the stdin of the client"))?
    }

    /// The client sends `bytes` to the stdin, after `bytes_sent` earlier bytes, and waits until
    /// the session has taken them.
    async fn send_to_the_stdin(&mut self, bytes_sent: u64, bytes: &[u8]) -> anyhow::Result<()> {
        self.sender
            .send(stdin_item_request(&self.accepted, bytes_sent, bytes))
            .await?;
        self.wait_until_the_stdin_was_taken(bytes_sent + bytes.len() as u64 - 1)
            .await
    }
}

/// The cancellation terminals in the oplog of an agent, in oplog order.
async fn stream_cancels(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
) -> anyhow::Result<Vec<golem_common::model::durable_stream::StreamTerminalRecord>> {
    use golem_common::model::durable_stream::{StreamError, StreamTerminal, StreamTerminalRecord};
    let mut cancels = Vec::new();
    for entry in executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            OplogIndex::INITIAL,
        )
        .await?
    {
        if let PublicOplogEntry::StreamTerminal(terminal) = &entry.entry {
            let record = StreamTerminalRecord::from_value(terminal.record.value())
                .map_err(anyhow::Error::msg)?;
            if matches!(
                record.terminal,
                StreamTerminal::ConsumerCancelled { .. }
                    | StreamTerminal::Failed(StreamError::Cancelled)
                    | StreamTerminal::Failed(StreamError::Interrupted(_))
            ) {
                cancels.push(record);
            }
        }
    }
    Ok(cancels)
}

/// Starts an executor that has the native test tool as `native-streaming`, with the component
/// whose agents may call it.
async fn start_an_executor_with_the_native_streaming_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
) -> anyhow::Result<(
    TestContext,
    Arc<TestEnvironmentStateService>,
    TestWorkerExecutor,
    golem_common::model::component::ComponentId,
)> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".to_string();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(native_deployment_state(
            context.account_id,
            "ToolStreamingCaller",
            streaming,
            native_test_tool_metadata(),
        )),
    );
    Ok((context, environment_state, executor, caller_component.id))
}

/// Starts `native-streaming run` in `mode` from outside a new agent. The body is a native one:
/// a host task reads the stdin of the call for it. The client holds that stdin open.
async fn start_an_external_native_run(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    mode: &str,
) -> anyhow::Result<RunningExternalToolCall> {
    let (context, environment_state, executor, caller_component) =
        start_an_executor_with_the_native_streaming_tool(last_unique_id, deps, caller).await?;
    let worker_id = executor
        .start_agent(
            &caller_component,
            agent_key!("ToolStreamingCaller", "external-native"),
        )
        .await?;
    let (sender, responses, accepted) = start_external_run_of(
        &executor,
        &context,
        &worker_id.agent_id,
        "native-streaming",
        mode,
    )
    .await?;
    Ok(RunningExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        sender,
        responses,
        accepted,
        stdout: Vec::new(),
    })
}

/// A native tool body writes each chunk of its stdin to its stdout. It gets what the client
/// sent, and a clean end of the stdin ends its reading.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_native_tool_reads_the_stdin_of_a_client_call_to_its_clean_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut call = start_an_external_native_run(last_unique_id, deps, caller, "echo").await?;
    call.read_stdout_until_it_is("native:").await?;
    call.send_to_the_stdin(0, b"abc").await?;
    call.send_to_the_stdin(3, b"de").await?;
    call.sender
        .send(stdin_close_request_after(
            &call.accepted,
            StdinClose::End,
            5,
        ))
        .await?;
    call.stdout.extend(
        stdout_of_a_successful_run(&mut call.responses, "the end of the native call").await?,
    );
    assert_eq!(String::from_utf8_lossy(&call.stdout), "native:abcde");
    let cancels = stream_cancels(&call.executor, &call.worker_id.agent_id).await?;
    assert!(
        cancels.is_empty(),
        "nothing cancels a stdin that was read to its clean end: {cancels:?}"
    );
    Ok(())
}

/// The client cancels the stdin of a call to a native tool body. The body's read must give the
/// cancel, not the end of the stream: this tool fails on a read that fails, and it would end
/// with a success on a clean end.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_native_tool_reads_a_cancelled_stdin_of_a_client_call_as_cancelled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut call = start_an_external_native_run(last_unique_id, deps, caller, "echo").await?;
    call.read_stdout_until_it_is("native:").await?;
    call.send_to_the_stdin(0, b"abc").await?;
    call.sender
        .send(stdin_close_request_after(
            &call.accepted,
            StdinClose::Cancel,
            3,
        ))
        .await?;
    let failure = stdout_of_a_successful_run(&mut call.responses, "the end of the native call")
        .await
        .expect_err("the tool read a clean end for a stdin that the client cancelled");
    let failure = format!("{failure:#}");
    assert!(
        failure.contains("ByteStreamFailure::Failed(\\\"stream producer failed\\\")"),
        "the call did not fail on the interrupted read of the tool: {failure}"
    );
    Ok(())
}

/// The tool calls that background work makes after its method returned run in the method's tool
/// parent, which stays open until the background work drained: the caller gets the result first,
/// then an incapable and a capable tool call complete, both live and after an executor restart
/// that replays the recorded result. Each call starts and ends between the method's
/// `AgentInvocationFinished` and its single `AgentInvocationSettled`. A second executor restart
/// after the settlement replays those calls without making them again.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn tool_calls_after_the_return_settle_between_the_result_and_settled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let mut executor = start_with_agent_sockets(deps, &context, overrides()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_path = deps
        .component_directory
        .join(format!("{}.wasm", provider.wasm_name));
    let metadata = extract_component_metadata(&provider_path, false, true).await?;
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    for bindings in deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let mut promise_checkpoints = PromiseCheckpointServer::start().await?;

    for restart in [false, true] {
        let value = if restart { "replayed" } else { "live" };
        let agent_id = agent_key!(
            "ToolStreamingCaller",
            format!("tool-calls-after-return-{value}")
        );
        let worker_id = executor
            .start_agent_with(
                &caller_component.id,
                agent_id.clone(),
                promise_checkpoints.agent_env("CALLER"),
                Vec::new(),
            )
            .await?;
        let result: String = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            executor.invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "tool_calls_after_return",
                data_value!(value),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("the result waited for the background tool calls"))??
        .into_typed()?;
        assert_eq!(result, format!("returned({value})"));
        let checkpoint = promise_checkpoints.reach("tool-calls-after-return").await?;

        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let invocation = after_return_invocation(&oplog);
        let finished = after_return_finished(&oplog, &invocation)
            .expect("the result is recorded before the background tool calls");
        assert!(
            after_return_settled(&oplog, &invocation).is_empty(),
            "the method is not settled while its background work waits"
        );
        assert!(
            after_return_tool_starts(&oplog).is_empty(),
            "no tool call starts before the background work continues"
        );

        if restart {
            drop(executor);
            executor = start_with_agent_sockets(deps, &context, overrides()).await?;
        }
        executor
            .complete_promise(
                &worker_id.environment_id,
                &executor
                    .promise_id(&worker_id, checkpoint.oplog_index)
                    .await?,
                Vec::new(),
            )
            .await?;

        let oplog = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                if !after_return_settled(&oplog, &invocation).is_empty() {
                    return Ok::<_, anyhow::Error>(oplog);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the background tool calls did not settle ({value})"))??;
        let settled = after_return_settled(&oplog, &invocation);
        assert_eq!(
            settled.len(),
            1,
            "the method settles exactly once ({value})"
        );
        let settled = settled[0];
        assert!(settled > finished);
        let tool_starts = after_return_tool_starts(&oplog);
        assert_eq!(
            tool_starts.len(),
            2,
            "the incapable and the capable tool call each start once ({value})"
        );
        for start in tool_starts {
            assert!(
                finished < start && start < settled,
                "the tool call at {start} starts between the result at {finished} and the \
                 settlement at {settled} ({value})"
            );
            let ends = oplog
                .iter()
                .filter(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start)
                })
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            assert!(
                ends.len() == 1 && finished < ends[0] && ends[0] < settled,
                "the tool call at {start} ends once between the result and the settlement: \
                 {ends:?} ({value})"
            );
        }
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
            0,
            "no tool call fails ({value})"
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(started)
                        if matches!(
                            &started.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.method_name.replace('-', "_") == "tool_calls_after_return"
                        )
                ))
                .count(),
            1,
            "the method runs once ({value})"
        );
        assert_eq!(
            executor
                .get_file_contents(&worker_id, "/after-return-capable.bin")
                .await?,
            value.as_bytes()
        );
        assert_eq!(
            executor
                .get_file_contents(&worker_id, "/after-return-incapable.txt")
                .await?,
            format!("no-stream:{value}").as_bytes()
        );

        if restart {
            // A restart after the settlement replays the tool calls that lie between the result
            // and the settlement without making them again.
            let starts = |oplog: &[PublicOplogEntryWithIndex]| {
                oplog
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Start(_)))
                    .map(|entry| entry.oplog_index)
                    .collect::<Vec<_>>()
            };
            drop(executor);
            executor = start_with_agent_sockets(deps, &context, overrides()).await?;
            let probe: String = executor
                .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
                .await?
                .into_typed()?;
            assert_eq!(probe, "replayed");
            let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_eq!(
                starts(&replayed),
                starts(&oplog),
                "the replay after the settlement makes no durable call again"
            );
            assert_eq!(
                after_return_settled(&replayed, &invocation),
                vec![settled],
                "the replayed method keeps its single settlement"
            );
            assert_eq!(
                executor
                    .get_file_contents(&worker_id, "/after-return-capable.bin")
                    .await?,
                value.as_bytes()
            );
            assert_eq!(
                executor
                    .get_file_contents(&worker_id, "/after-return-incapable.txt")
                    .await?,
                format!("no-stream:{value}").as_bytes()
            );
        }
    }

    drop(promise_checkpoints);
    Ok(())
}

/// The invocation ID of the started `tool_calls_after_return` invocation.
fn after_return_invocation(
    oplog: &[PublicOplogEntryWithIndex],
) -> golem_common::model::InvocationId {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name.replace('-', "_") == "tool_calls_after_return" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("tool_calls_after_return started")
}

fn after_return_finished(
    oplog: &[PublicOplogEntryWithIndex],
    invocation: &golem_common::model::InvocationId,
) -> Option<OplogIndex> {
    oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::AgentInvocationFinished(finished)
            if finished.invocation_id == *invocation =>
        {
            Some(entry.oplog_index)
        }
        _ => None,
    })
}

fn after_return_settled(
    oplog: &[PublicOplogEntryWithIndex],
    invocation: &golem_common::model::InvocationId,
) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationSettled(settled)
                    if settled.invocation_id == *invocation
            )
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// The `Start`s of the tool entity invocations in `oplog`.
fn after_return_tool_starts(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(parameters)
                    if parameters.function_name == "golem::entity::invoke"
            ) && matches!(
                &entry.attribution,
                PublicOplogEntryAttribution::Entity(entity)
                    if entity.invocation.entity.kind == PublicAgentEntityKind::Tool
            )
        })
        .map(|entry| entry.oplog_index)
        .collect()
}
