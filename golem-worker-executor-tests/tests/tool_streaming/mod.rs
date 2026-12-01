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
mod standalone_and_ephemeral_owners;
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
