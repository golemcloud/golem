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
mod caller_chains;
mod chunk_f_policy_acceptance;
mod chunk_m_stream_deltas;
mod completed_reconstruction;
mod dropped_waits;
mod durable_entity_blob;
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

#[derive(Debug, FromSchema)]
struct TsStreamEvidence {
    output: Vec<u8>,
    bytes_read: u64,
}

#[derive(Debug, FromSchema)]
struct TsCompletionEvidence {
    output: Vec<u8>,
    stdout_terminal: String,
    result_terminal: String,
}

#[derive(Debug, FromSchema)]
struct TsDualOutputEvidence {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    result_terminal: String,
}

#[derive(Debug, FromSchema)]
struct ScalaStreamEvidence {
    output: String,
    bytes_read: i64,
}

#[derive(Debug, FromSchema)]
struct ScalaCleanupEvidence {
    error: String,
    stdin_cancelled: bool,
    stdout_terminal: String,
}

#[derive(Debug, FromSchema)]
struct ScalaOutputEvidence {
    bytes: Vec<i32>,
    terminal: String,
    result: String,
}

#[derive(Debug, FromSchema)]
struct ScalaDualOutputEvidence {
    stdout: Vec<i32>,
    stderr: Vec<i32>,
    result: String,
}

async fn invoke_cli_tool_version(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    environment_state: &TestEnvironmentStateService,
    caller_component: &golem_common::model::component::ComponentDto,
    provider: &PrecompiledComponent,
    tool_name: &str,
    expected_version: &str,
    expected_stdout: &str,
) -> anyhow::Result<()> {
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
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
    let mut deployment = ToolDeployment::new(context.account_id, &provider_component)
        .tools(metadata.tools)
        .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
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

    let evidence: CliToolEvidence = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_key!("ToolStreamingCaller", format!("{tool_name}-version")),
            "builtin_cli",
            data_value!(tool_name, "/workspace", vec!["--version"]),
        )
        .await?
        .into_typed()?;
    assert_eq!(evidence.exit_code, 0);
    assert!(evidence.stderr.is_empty());
    let stdout = String::from_utf8(evidence.stdout)?;
    if expected_version.is_empty() {
        assert!(stdout.starts_with('v'));
        assert!(stdout.ends_with('\n'));
    } else {
        assert_eq!(stdout, expected_stdout);
    }
    Ok(())
}

async fn exercise_npm_lifecycle_completion(
    executor: &TestWorkerExecutor,
    caller_component: &golem_common::model::component::ComponentDto,
) -> anyhow::Result<()> {
    for (name, extension, source, expected_code, expected_stdout, expected_stderr) in [
        (
            "missing-ts",
            "ts",
            "import './normalizeWhitespace.test.ts';",
            1,
            "",
            "ERR_MODULE_NOT_FOUND",
        ),
        (
            "missing-cjs",
            "cjs",
            "require('./normalizeWhitespace.test.cjs');",
            1,
            "",
            "MODULE_NOT_FOUND",
        ),
        (
            "missing-esm",
            "mjs",
            "import './normalizeWhitespace.test.mjs';",
            1,
            "",
            "ERR_MODULE_NOT_FOUND",
        ),
        (
            "throw",
            "cjs",
            "throw new Error('controlled child failure');",
            1,
            "",
            "controlled child failure",
        ),
        (
            "exit-seven",
            "cjs",
            "process.stdout.write('before exit\\n'); process.exit(7);",
            7,
            "before exit\n",
            "",
        ),
        (
            "exit-code-seven",
            "cjs",
            "process.stderr.write('diagnostic\\n'); process.exitCode = 7;",
            7,
            "",
            "diagnostic\n",
        ),
        (
            "success",
            "cjs",
            "process.stdout.write('child success\\n');",
            0,
            "child success\n",
            "",
        ),
        (
            "warning",
            "cjs",
            "process.stderr.write('successful warning\\n');",
            0,
            "",
            "successful warning\n",
        ),
    ] {
        let owner = format!("npm-lifecycle-{name}");
        let fixture = serde_json::json!({ "extension": extension, "source": source });
        let setup = format!(
            r##"
const fs = require('node:fs');
const fixture = {fixture};
fs.mkdirSync('tests', {{ recursive: true }});
fs.writeFileSync('tests/run.' + fixture.extension, fixture.source);
fs.writeFileSync('package.json', JSON.stringify({{
  name: 'npm-status-fixture', version: '1.0.0', private: true, type: 'module',
  scripts: {{
    test: 'node tests/run.' + fixture.extension,
    posttest: `node -e "require('node:fs').writeFileSync('posttest-ran', 'yes')"`
  }}
}}));
"##
        );
        let setup_result = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "node",
            "/workspace",
            vec!["-e", &setup],
        )
        .await?;
        assert_eq!(setup_result.exit_code, 0, "{name}: {setup_result:?}");
        assert!(setup_result.stdout.is_empty());
        assert!(setup_result.stderr.is_empty());

        let result = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "npm",
            "/workspace",
            vec!["test"],
        )
        .await?;
        let stdout = String::from_utf8(result.stdout)?;
        let stderr = String::from_utf8(result.stderr)?;
        assert_eq!(
            result.exit_code, expected_code,
            "{name}: stdout={stdout}; stderr={stderr}"
        );
        if !expected_stdout.is_empty() {
            assert!(stdout.contains(expected_stdout), "{name}: {stdout}");
        }
        if expected_stderr.is_empty() {
            assert!(stderr.is_empty(), "{name}: {stderr}");
        } else {
            assert!(stderr.contains(expected_stderr), "{name}: {stderr}");
        }

        // Check the lifecycle effect separately from the command's return value.
        let posttest = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "node",
            "/workspace",
            vec![
                "-e",
                "console.log(require('node:fs').existsSync('posttest-ran'))",
            ],
        )
        .await?;
        assert_eq!(posttest.exit_code, 0, "{name}: {posttest:?}");
        assert_eq!(
            posttest.stdout,
            if expected_code == 0 {
                b"true\n".as_slice()
            } else {
                b"false\n".as_slice()
            },
            "{name}"
        );
        assert!(posttest.stderr.is_empty());

        // A failed child must not poison the next tool invocation on the same owner.
        let followup = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "npm",
            "/workspace",
            vec!["--version"],
        )
        .await?;
        assert_eq!(followup.exit_code, 0, "{name}: {followup:?}");
        assert_eq!(followup.stdout, b"10.9.9\n", "{name}");
        assert!(followup.stderr.is_empty());
    }
    Ok(())
}

async fn invoke_git_tool_success(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    command: &str,
    fields: BTreeMap<&str, SchemaValue>,
) -> anyhow::Result<Option<SchemaValue>> {
    invoke_git_tool_success_with_key(
        executor,
        worker_id,
        fingerprint,
        IdempotencyKey::fresh(),
        caller,
        definition,
        command,
        fields,
    )
    .await
}

async fn invoke_git_tool_success_with_key(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    idempotency_key: IdempotencyKey,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    command: &str,
    mut fields: BTreeMap<&str, SchemaValue>,
) -> anyhow::Result<Option<SchemaValue>> {
    fields
        .entry("authentication")
        .or_insert(SchemaValue::Option { inner: None });
    if command == "config" {
        for key in ["add", "get-all", "unset", "unset-all"] {
            fields.entry(key).or_insert(SchemaValue::Bool(false));
        }
    }
    let command_path = vec![command.to_string()];
    let command_index = definition
        .command_index_by_path(&command_path)
        .ok_or_else(|| anyhow::anyhow!("git command '{command}' does not exist"))?;
    let model = definition.canonical_input_model(command_index)?;
    let schema = model.record_schema.clone();
    let values = model
        .fields
        .iter()
        .map(|field| {
            fields
                .get(field.name.as_str())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing canonical git field '{}'", field.name))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    invoke_git_tool_input(
        executor,
        worker_id,
        fingerprint,
        idempotency_key,
        caller,
        command_path,
        TypedSchemaValue::new(schema, SchemaValue::Record { fields: values }),
    )
    .await
}

/// Runs git from a command line, parsed the way the CLI and the bash tool parse it.
async fn invoke_git_tool_argv_success(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    args: &[&str],
) -> anyhow::Result<Option<SchemaValue>> {
    let command_line = args.join(" ");
    let argv = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
    let parsed = argv::parse(definition, &argv)
        .map_err(|error| anyhow::anyhow!("git {command_line} was rejected: {error}"))?;
    let ParsedToolArguments::Invoke {
        command_path,
        input,
    } = parsed
    else {
        anyhow::bail!("git {command_line} printed help instead of running");
    };
    invoke_git_tool_input(
        executor,
        worker_id,
        fingerprint,
        IdempotencyKey::fresh(),
        caller,
        command_path,
        *input,
    )
    .await
}

async fn invoke_git_tool_input(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    idempotency_key: IdempotencyKey,
    caller: golem_common::model::caller::Caller,
    command_path: Vec<String>,
    input: TypedSchemaValue,
) -> anyhow::Result<Option<SchemaValue>> {
    let command = command_path.join(" ");
    let output = executor
        .invoke_external_tool(
            worker_id,
            fingerprint,
            idempotency_key,
            ToolName::try_from("git").unwrap(),
            command_path,
            input,
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result } = output.result else {
        anyhow::bail!("expected git tool result, got {output:?}");
    };
    match result {
        Ok(result) => Ok(result.result.map(|value| value.into_parts().1)),
        Err(error) => anyhow::bail!("git {command} failed: {error:?}"),
    }
}

fn optional_string(value: Option<&str>) -> SchemaValue {
    SchemaValue::Option {
        inner: value.map(|value| Box::new(SchemaValue::String(value.to_string()))),
    }
}

fn string_list(values: &[&str]) -> SchemaValue {
    SchemaValue::List {
        elements: values
            .iter()
            .map(|value| SchemaValue::String((*value).to_string()))
            .collect(),
    }
}

fn optional_u64(value: Option<u64>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::u64()),
        SchemaValue::Option {
            inner: value.map(|value| Box::new(SchemaValue::U64(value))),
        },
    )
}

fn optional_u32(value: Option<u32>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::u32()),
        SchemaValue::Option {
            inner: value.map(|value| Box::new(SchemaValue::U32(value))),
        },
    )
}

fn optional_bool(value: Option<bool>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::bool()),
        SchemaValue::Option {
            inner: value.map(|value| Box::new(SchemaValue::Bool(value))),
        },
    )
}

fn web_fetch_input(
    url: String,
    timeout_ms: Option<u64>,
    max_response_bytes: Option<u64>,
    max_redirects: Option<u32>,
    convert_html_to_text: Option<bool>,
) -> TypedSchemaValue {
    let timeout_ms = optional_u64(timeout_ms);
    let max_response_bytes = optional_u64(max_response_bytes);
    let max_redirects = optional_u32(max_redirects);
    let convert_html_to_text = optional_bool(convert_html_to_text);
    filesystem_tool_input(vec![
        ("url", SchemaType::string(), SchemaValue::String(url)),
        ("timeout-ms", timeout_ms.0, timeout_ms.1),
        (
            "max-response-bytes",
            max_response_bytes.0,
            max_response_bytes.1,
        ),
        ("max-redirects", max_redirects.0, max_redirects.1),
        (
            "convert-html-to-text",
            convert_html_to_text.0,
            convert_html_to_text.1,
        ),
    ])
}

async fn invoke_web_fetch(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    idempotency_key: IdempotencyKey,
    input: TypedSchemaValue,
) -> anyhow::Result<
    Result<
        Option<SchemaValue>,
        golem_common::model::oplog::payload::types::SerializableToolRpcError,
    >,
> {
    let command_index = definition
        .command_index_by_path(&[])
        .expect("web-fetch root command exists");
    let input_schema = definition.canonical_input_record_schema(command_index)?;
    let (_, input_value) = input.into_parts();
    let output = executor
        .invoke_external_tool(
            worker_id,
            fingerprint,
            idempotency_key,
            ToolName::try_from("web-fetch").unwrap(),
            Vec::new(),
            TypedSchemaValue::new(input_schema, input_value),
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result } = output.result else {
        anyhow::bail!("expected web-fetch external tool result, got {output:?}");
    };
    Ok(result.map(|result| result.result.map(|value| value.into_parts().1)))
}

fn expect_web_fetch_success(
    result: Result<Option<SchemaValue>, SerializableToolRpcError>,
) -> anyhow::Result<(String, u16, Option<String>, String, bool)> {
    let Ok(Some(SchemaValue::Record { fields })) = result else {
        anyhow::bail!("expected successful web-fetch record, got {result:?}");
    };
    let [
        SchemaValue::String(final_url),
        SchemaValue::U16(status),
        SchemaValue::Option {
            inner: content_type,
        },
        SchemaValue::String(content),
        SchemaValue::Bool(truncated),
    ] = fields.as_slice()
    else {
        anyhow::bail!("unexpected web-fetch result fields: {fields:?}");
    };
    let content_type = match content_type {
        Some(value) => match value.as_ref() {
            SchemaValue::String(value) => Some(value.clone()),
            other => anyhow::bail!("unexpected web-fetch content type: {other:?}"),
        },
        None => None,
    };
    Ok((
        final_url.clone(),
        *status,
        content_type,
        content.clone(),
        *truncated,
    ))
}

struct WebFetchHttpServers {
    source_port: u16,
    target_port: u16,
    source_server: tokio::task::JoinHandle<()>,
    source_requests: Arc<AtomicUsize>,
    target_requests: Arc<AtomicUsize>,
    target_server: tokio::task::JoinHandle<()>,
    bounded_body_gate: Arc<tokio::sync::Notify>,
    timeout_started: tokio::sync::oneshot::Receiver<()>,
    timeout_cancelled: tokio::sync::oneshot::Receiver<()>,
    interrupted_started: tokio::sync::oneshot::Receiver<()>,
    interrupted_requests: Arc<AtomicUsize>,
}

async fn start_web_fetch_http_servers() -> WebFetchHttpServers {
    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    let target_requests = Arc::new(AtomicUsize::new(0));
    let target_requests_for_route = target_requests.clone();
    let target_server = tokio::spawn(async move {
        let app = Router::new().route(
            "/cross-host-final",
            get(move || async move {
                target_requests_for_route.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .header("content-type", "text/plain; charset=utf-8")
                    .body(Body::from("cross-host target"))
                    .unwrap()
            }),
        );
        axum::serve(target_listener, app).await.unwrap();
    });

    let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source_port = source_listener.local_addr().unwrap().port();
    let cross_host_location = format!("http://127.0.0.1:{target_port}/cross-host-final");
    let source_requests = Arc::new(AtomicUsize::new(0));
    let source_requests_for_routes = source_requests.clone();
    let bounded_body_gate = Arc::new(tokio::sync::Notify::new());
    let bounded_body_gate_for_route = bounded_body_gate.clone();
    let (timeout_started_tx, timeout_started) = tokio::sync::oneshot::channel();
    let timeout_started_tx = Arc::new(tokio::sync::Mutex::new(Some(timeout_started_tx)));
    let (timeout_cancelled_tx, timeout_cancelled) = tokio::sync::oneshot::channel();
    let timeout_cancelled_tx = Arc::new(tokio::sync::Mutex::new(Some(timeout_cancelled_tx)));
    let (interrupted_started_tx, interrupted_started) = tokio::sync::oneshot::channel();
    let interrupted_started_tx = Arc::new(tokio::sync::Mutex::new(Some(interrupted_started_tx)));
    let interrupted_requests = Arc::new(AtomicUsize::new(0));
    let interrupted_requests_for_route = interrupted_requests.clone();
    let source_server = tokio::spawn(async move {
        let app = Router::new()
            .route(
                "/html",
                get(|| async {
                    Response::builder()
                        .header("content-type", "text/html; charset=utf-8")
                        .body(Body::from(
                            "<html><body><h1>Fetch title</h1><script>hidden()</script><p>Readable body.</p></body></html>",
                        ))
                        .unwrap()
                }),
            )
            .route(
                "/missing",
                get(|| async {
                    Response::builder()
                        .status(axum::http::StatusCode::NOT_FOUND)
                        .header("content-type", "text/plain")
                        .body(Body::from("missing body"))
                        .unwrap()
                }),
            )
            .route(
                "/relative",
                get(|| async {
                    Response::builder()
                        .status(axum::http::StatusCode::FOUND)
                        .header("location", "/relative-final")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/relative-final",
                get(|| async {
                    Response::builder()
                        .header("content-type", "text/plain")
                        .body(Body::from("relative target"))
                        .unwrap()
                }),
            )
            .route(
                "/cross-host",
                get(move || {
                    let location = cross_host_location.clone();
                    async move {
                        Response::builder()
                            .status(axum::http::StatusCode::TEMPORARY_REDIRECT)
                            .header("location", location)
                            .body(Body::empty())
                            .unwrap()
                    }
                }),
            )
            .route(
                "/streaming",
                get(move || {
                    let gate = bounded_body_gate_for_route.clone();
                    async move {
                        let (body_tx, body_rx) = tokio::sync::mpsc::channel(3);
                        tokio::spawn(async move {
                            body_tx
                                .send(Ok::<_, Infallible>(Bytes::from_static(b"abc")))
                                .await
                                .ok();
                            // Reaching the configured limit must stop the fetch even if the peer
                            // keeps the response stream open without sending another byte.
                            body_tx
                                .send(Ok(Bytes::from_static(b"de")))
                                .await
                                .ok();
                            gate.notified().await;
                            body_tx
                                .send(Ok(Bytes::from_static(b"ghi")))
                                .await
                                .ok();
                        });
                        Response::builder()
                            .header("content-type", "text/plain")
                            .body(Body::from_stream(ReceiverStream::new(body_rx)))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/slow-stream",
                get(move || {
                    let started = timeout_started_tx.clone();
                    let cancelled = timeout_cancelled_tx.clone();
                    async move {
                        let (body_tx, body_rx) = tokio::sync::mpsc::channel(1);
                        tokio::spawn(async move {
                            if body_tx
                                .send(Ok::<_, Infallible>(Bytes::from_static(b"started")))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            if let Some(started) = started.lock().await.take() {
                                started.send(()).ok();
                            }
                            body_tx.closed().await;
                            if let Some(cancelled) = cancelled.lock().await.take() {
                                cancelled.send(()).ok();
                            }
                        });
                        Response::builder()
                            .header("content-type", "text/plain")
                            .body(Body::from_stream(ReceiverStream::new(body_rx)))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/slow-headers",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    Response::builder()
                        .header("content-type", "text/plain")
                        .body(Body::from("too late"))
                        .unwrap()
                }),
            )
            .route(
                "/interrupted",
                get(move || {
                    let attempt = interrupted_requests_for_route.fetch_add(1, Ordering::SeqCst);
                    let started = interrupted_started_tx.clone();
                    async move {
                        if attempt > 0 {
                            return Response::builder()
                                .header("content-type", "text/plain")
                                .body(Body::from("retried after interruption"))
                                .unwrap();
                        }

                        let (body_tx, body_rx) = tokio::sync::mpsc::channel(1);
                        tokio::spawn(async move {
                            if body_tx
                                .send(Ok::<_, Infallible>(Bytes::from_static(b"started")))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            if let Some(started) = started.lock().await.take() {
                                started.send(()).ok();
                            }
                            body_tx.closed().await;
                        });
                        Response::builder()
                            .header("content-type", "text/plain")
                            .body(Body::from_stream(ReceiverStream::new(body_rx)))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/invalid-utf8",
                get(|| async {
                    Response::builder()
                        .header("content-type", "text/plain; charset=utf-8")
                        .body(Body::from(Bytes::from_static(&[0xff])))
                        .unwrap()
                }),
            )
            .route(
                "/binary",
                get(|| async {
                    Response::builder()
                        .header("content-type", "application/octet-stream")
                        .body(Body::from(Bytes::from_static(&[0, 1, 2, 3])))
                        .unwrap()
                }),
            )
            .route(
                "/cycle",
                get(|| async {
                    Response::builder()
                        .status(axum::http::StatusCode::MOVED_PERMANENTLY)
                        .header("location", "/cycle#again")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .layer(axum::middleware::from_fn(
                move |request: Request, next: axum::middleware::Next| {
                let requests = source_requests_for_routes.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    next.run(request).await
                }
                },
            ));
        axum::serve(source_listener, app).await.unwrap();
    });

    WebFetchHttpServers {
        source_port,
        target_port,
        source_server,
        source_requests,
        target_requests,
        target_server,
        bounded_body_gate,
        timeout_started,
        timeout_cancelled,
        interrupted_started,
        interrupted_requests,
    }
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn typescript_generated_client_streams_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_ts_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_ts_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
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
    let provider_path = deps
        .component_directory
        .join(format!("{}.wasm", provider.wasm_name));
    let metadata = extract_component_metadata(&provider_path, false, true).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            ToolDeployment::new(context.account_id, &provider_component)
                .tools(metadata.tools)
                .bound_to("TsToolStreamingCaller")
                .build(),
        ),
    );

    let agent_id = agent_key!("TsToolStreamingCaller", "ts-live");
    let worker = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let evidence: TsStreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "markerBeforeEof",
            data_value!(b"typescript-live".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_eq!(evidence.output, b"ts-marker:typescript-live");
    assert_eq!(evidence.bytes_read, 15);

    for await_timer in [false, true] {
        let evidence: TsStreamEvidence = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "timerExportBoundary",
                data_value!(await_timer),
            )
            .await?
            .into_typed()?;
        assert_eq!(evidence.output, b"ts-before-return:");
        assert_eq!(evidence.bytes_read, 0);
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let promises = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::api::create_promise" =>
                {
                    Some((entry.oplog_index, start.parent_start_index))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            promises.len(),
            usize::from(await_timer) + 1,
            "the JavaScript binding drains referenced timers before export publication"
        );
        let (promise, parent) = promises.last().unwrap();
        let parent = parent.expect("the timer belongs to its tool entity");
        assert!(oplog.iter().any(|entry| entry.oplog_index == parent
            && matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::entity::invoke")));
        let promise_end = oplog
            .iter()
            .find(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == *promise))
            .expect("the timer creates its promise successfully");
        let entity_end = oplog
            .iter()
            .find(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == parent))
            .expect("the tool returns successfully");
        assert!(promise_end.oplog_index < entity_end.oplog_index);
    }

    let failure: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "typedStdoutFailure",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(failure, "resource-exhausted");

    let declared: TsCompletionEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "declaredErrorCompletion",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(declared.output, b"ts-declared:");
    assert_eq!(declared.stdout_terminal, "finished");
    assert_eq!(declared.result_terminal, "declared-error");

    let dual: TsDualOutputEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "dualOutputDeclaredError",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(dual.stdout, vec![0, 127, 128, 255]);
    assert_eq!(dual.stderr, vec![255, 128, 1, 2]);
    assert_eq!(dual.result_terminal, "declared-error");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn scala_generated_client_streams_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;

    let stored_component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let component_path = deps
        .component_directory
        .join(format!("{}.wasm", component.wasm_name));
    let metadata = extract_component_metadata(&component_path, false, true).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        stored_component.id,
        stored_component.revision,
        Some(
            ToolDeployment::new(context.account_id, &stored_component)
                .tools(metadata.tools)
                .bound_to("ScalaToolStreamingCaller")
                .build(),
        ),
    );

    let agent_id = agent_key!("ScalaToolStreamingCaller", "scala-live");
    let evidence: ScalaStreamEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "markerBeforeEof",
            data_value!("scala-live"),
        )
        .await?
        .into_typed()?;
    assert_eq!(evidence.output, "scala-marker:scala-live");
    assert_eq!(evidence.bytes_read, 10);

    for (mode, terminal, result) in [
        ("finish", "finished", "done"),
        ("fail", "failed:stream producer failed", "done"),
        ("unit", "finished", "unit"),
        ("plain", "none", "plain"),
    ] {
        let output: ScalaOutputEvidence = executor
            .invoke_and_await_agent(
                &stored_component,
                &agent_id,
                "outputEvidence",
                data_value!(mode),
            )
            .await?
            .into_typed()?;
        assert_eq!(
            output.bytes,
            if mode == "plain" {
                vec![]
            } else {
                vec![0, 127, 128, 255]
            },
            "{mode}"
        );
        assert_eq!(output.terminal, terminal, "{mode}");
        assert_eq!(output.result, result, "{mode}");
    }

    let cleanup: ScalaCleanupEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "invalidCommandPathCleanup",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(cleanup.error, "invalid-command-path:missing");
    assert!(cleanup.stdin_cancelled);
    assert_eq!(cleanup.stdout_terminal, "failed");

    let declared: ScalaOutputEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "declaredErrorCompletion",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        declared.bytes,
        b"scala-declared:"
            .iter()
            .map(|byte| i32::from(*byte))
            .collect::<Vec<_>>()
    );
    assert_eq!(declared.terminal, "finished");
    assert_eq!(declared.result, "declared:expected");

    let dual: ScalaDualOutputEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "dualOutputDeclaredError",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(dual.stdout, vec![0, 127, 255]);
    assert_eq!(dual.stderr, vec![128, 1, 2]);
    assert_eq!(dual.result, "declared:dual-expected");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn moonbit_generated_client_streams_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;

    let stored_component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let component_path = deps
        .component_directory
        .join(format!("{}.wasm", component.wasm_name));
    let metadata = extract_component_metadata(&component_path, false, true).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        stored_component.id,
        stored_component.revision,
        Some(
            ToolDeployment::new(context.account_id, &stored_component)
                .tools(metadata.tools)
                .bound_to("MoonBitToolStreamingCaller")
                .build(),
        ),
    );

    let agent_id = agent_key!("MoonBitToolStreamingCaller", "moonbit-live");
    let worker_id = executor
        .start_agent(&stored_component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    let payload = b"moonbit-live".to_vec();
    let payload_value = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::binary(BinaryRestrictions::default())),
        SchemaValue::Binary(BinaryValuePayload {
            bytes: payload.clone(),
            mime_type: None,
        }),
    );
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "marker_before_eof",
            build_input_record(vec![payload_value])?,
        ),
    )
    .await;
    let bytes_read: u64 = match result {
        Ok(result) => result?.into_typed()?,
        Err(_) => {
            let active = executor.active_entity_metadata(&owned_agent_id).await;
            anyhow::bail!("MoonBit streaming call timed out; active metadata: {active:#?}")
        }
    };
    assert_eq!(bytes_read, payload.len() as u64);

    let explicit_failure: String = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "explicit_stdout_failure",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(explicit_failure, "resource-exhausted:ok");

    let declared: String = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "declared_error_completion",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(declared, "finished:declared:expected");

    let dual: MoonBitDualOutputEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "dual_output_declared_error",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(dual.stdout, b"moon-out:\x00\xff");
    assert_eq!(dual.stderr, b"moon-err:\x80!");
    assert_eq!(dual.result, "declared:dual-expected");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn native_external_tool_session_delivers_stdout_before_input_eof(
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
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let BaselineToolDeployment {
        component: caller_component,
        mut deployment,
        ..
    } = BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
    for bindings in deployment.tool_bindings.values_mut() {
        bindings
            .get_mut(&ToolName::try_from("streaming").unwrap())
            .unwrap()
            .filesystem_access = ToolFilesystemAccess::Allowed;
    }
    let tool_type_id =
        deployment.registered_tools[&ToolName::try_from("streaming").unwrap()].type_id;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let key = IdempotencyKey::fresh();
    let mut call = executor.standalone_tool(
        &caller_component,
        tool_type_id,
        "streaming",
        "run",
        &key,
        ToolModeInput {
            mode: "marker-echo".into(),
        }
        .into_typed_schema_value()?,
    )?;
    let worker_id = call.owned.clone();
    let tool_request = call.request.external_tool.as_mut().unwrap();
    tool_request.stdin = true;
    tool_request.stdout = true;
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(call.request)),
    };
    sender.send(start_request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let acceptance = responses
        .message()
        .await?
        .expect("native session acceptance");
    let Some(invocation_response::Response::Accepted(accepted)) = acceptance.response else {
        anyhow::bail!("native session was not accepted: {acceptance:?}");
    };
    let stdin_id = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("stdin role")
        .transport_stream_id;
    let stdout_id = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdout as i32))
        .expect("stdout role")
        .transport_stream_id;
    assert_ne!(stdin_id, stdout_id);
    let stdin_mapping = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.transport_stream_id == stdin_id)
        .expect("stdin mapping");
    let stdin_stream_id = stdin_mapping.handle.as_ref().unwrap().stream_id;
    let mut output = Vec::new();
    let mut stdout_cursor = None;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while output.len() < b"marker:".len() {
            match responses
                .message()
                .await?
                .expect("stdout before EOF")
                .response
            {
                Some(invocation_response::Response::OutputItem(item)) => {
                    assert_eq!(item.transport_stream_id, stdout_id);
                    stdout_cursor = Some(StreamCursor {
                        stream_id: item.durable_stream_id,
                        last_observed_offset: Some(item.durable_offset),
                    });
                    output.extend(item.packed_u8);
                }
                other => anyhow::bail!("expected stdout before submitting stdin, got {other:?}"),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(output, b"marker:");
    let mut changed = start_request.clone();
    let Some(invocation_request::Request::Start(start)) = &mut changed.request else {
        unreachable!()
    };
    start.external_tool.as_mut().unwrap().stdout = false;
    let mut retry = executor
        .client
        .clone()
        .invoke_agent_session(tokio_stream::iter([changed]))
        .await?
        .into_inner();
    let rejected = retry
        .message()
        .await?
        .expect("changed declaration response");
    assert!(
        matches!(rejected.response, Some(invocation_response::Response::Rejected(ref error)) if error.reason == golem_api_grpc::proto::golem::worker::InvocationRejectionReason::IdempotencyConflict as i32),
        "{rejected:?}"
    );

    // Lose the Store and the transport after the committed marker. Reattach by its offset,
    // not by replaying the already-observed bytes into the client.
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let Some(invocation_request::Request::Start(start)) = start_request.request else {
        unreachable!()
    };
    let (resumed_sender, receiver) = tokio::sync::mpsc::channel(8);
    resumed_sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                idempotency_key: accepted.idempotency_key,
                agent_id: accepted.agent_id,
                environment_id: start.environment_id,
                attachment_id: accepted.attachment_id,
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: accepted.callee_fingerprint,
                expected_epoch: accepted.epoch,
                operation: ResumeOperation::Takeover as i32,
                cursors: vec![stdout_cursor.unwrap()],
                auth_ctx: start.auth_ctx,
                caller: start.caller,
            })),
        })
        .await?;
    let mut resumed = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = resumed.message().await?.expect("takeover acceptance");
    let Some(invocation_response::Response::Accepted(resumed_accepted)) = response.response else {
        anyhow::bail!("takeover failed: {response:?}");
    };
    assert_eq!(resumed_accepted.epoch, accepted.epoch + 1);
    assert_eq!(
        resumed_accepted.stream_mappings.len(),
        accepted.stream_mappings.len()
    );
    for original in &accepted.stream_mappings {
        let resumed = resumed_accepted
            .stream_mappings
            .iter()
            .find(|mapping| mapping.transport_stream_id == original.transport_stream_id)
            .unwrap();
        assert_eq!(resumed.handle, original.handle);
        assert_eq!(resumed.role, original.role);
        assert_eq!(
            resumed.tool_byte_stream_role,
            original.tool_byte_stream_role
        );
    }
    drop(responses);
    drop(sender);
    let sender = resumed_sender;
    responses = resumed;
    let accepted = resumed_accepted;
    let bytes = vec![0, 255, 17, 128, 9];
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: stdin_id,
                sequence: 0,
                payload: Some(input_stream_item::Payload::PackedU8(bytes.clone())),
                durable_stream_id: stdin_stream_id,
                epoch: accepted.epoch,
            })),
        })
        .await?;
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: stdin_id,
                producer_sequence: bytes.len() as u64,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(
                    StreamTerminal::Finished
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                ),
                durable_stream_id: stdin_stream_id,
                epoch: accepted.epoch,
                ..Default::default()
            })),
        })
        .await?;
    let mut result_seen = false;
    let mut ended = false;
    let mut finished = false;
    while let Some(response) = responses.message().await? {
        match response.response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert_eq!(item.transport_stream_id, stdout_id);
                output.extend(item.packed_u8);
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_eq!(
                    StreamTerminal::try_from(end.outcome.clone().expect("terminal outcome"))
                        .map_err(anyhow::Error::msg)?,
                    StreamTerminal::Finished
                );
                assert_eq!(end.transport_stream_id, stdout_id);
                assert!(!ended);
                ended = true;
            }
            Some(invocation_response::Response::Result(result)) => {
                let Some(invocation_session_result::Result::ToolResult(result)) = result.result
                else {
                    anyhow::bail!("native session returned a non-tool result");
                };
                let result: golem_common::model::oplog::PublicExternalToolResult =
                    result.try_into().map_err(anyhow::Error::msg)?;
                let golem_common::model::oplog::PublicExternalToolResult::Success(result) = result
                else {
                    anyhow::bail!("tool failed: {result:?}");
                };
                let value = result.result.expect("stream summary");
                let SchemaValue::Record { fields } = value.value() else {
                    panic!("summary must be a record")
                };
                assert_eq!(fields[1], SchemaValue::U64(bytes.len() as u64));
                assert_eq!(fields[2], SchemaValue::Bool(false));
                result_seen = true;
            }
            Some(invocation_response::Response::InputAck(_)) => {}
            Some(invocation_response::Response::Finished(completion)) => {
                assert!(
                    matches!(
                        &completion.outcome,
                        Some(invocation_session_completion::Outcome::Success(_))
                    ),
                    "native external-tool session failed: {completion:?}"
                );
                finished = true;
            }
            other => anyhow::bail!("unexpected native session response: {other:?}"),
        }
    }
    assert_eq!(output, [b"marker:".as_slice(), bytes.as_slice()].concat());
    assert!(result_seen && ended && finished);
    drop(sender);
    drop(responses);
    drop(executor);

    // Replay must reconstruct the capable body from journals with no client socket.
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        None,
    );
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let (completed_sender, completed_receiver) = tokio::sync::mpsc::channel(1);
    completed_sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                idempotency_key: accepted.idempotency_key,
                agent_id: accepted.agent_id,
                environment_id: accepted.environment_id,
                attachment_id: accepted.attachment_id,
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: accepted.callee_fingerprint,
                expected_epoch: accepted.epoch,
                operation: ResumeOperation::Resume as i32,
                cursors: Vec::new(),
                auth_ctx: Some(executor.auth_ctx().into()),
                caller: Some(callers::account(context.account_id).into()),
            })),
        })
        .await?;
    let mut completed = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(completed_receiver))
        .await?
        .into_inner();
    let response = completed
        .message()
        .await?
        .expect("completed session acceptance");
    let Some(invocation_response::Response::Accepted(reopened)) = response.response else {
        anyhow::bail!("completed session resume failed: {response:?}");
    };
    assert_eq!(reopened.stream_mappings.len(), 2);
    for original in &accepted.stream_mappings {
        let mapping = reopened
            .stream_mappings
            .iter()
            .find(|mapping| mapping.transport_stream_id == original.transport_stream_id)
            .expect("same binding after result publication and restart");
        assert_eq!(mapping.handle, original.handle);
        assert_eq!(mapping.role, original.role);
    }
    let mut completed_result = false;
    let mut completed_finished = false;
    while let Some(response) = completed.message().await? {
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                assert!(matches!(
                    result.result,
                    Some(invocation_session_result::Result::ToolResult(_))
                ));
                completed_result = true;
            }
            Some(invocation_response::Response::Finished(completion)) => {
                assert!(matches!(
                    completion.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ));
                completed_finished = true;
            }
            Some(invocation_response::Response::OutputItem(_)) => {}
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_eq!(
                    StreamTerminal::try_from(end.outcome.expect("terminal outcome"))
                        .map_err(anyhow::Error::msg)?,
                    StreamTerminal::Finished
                );
            }
            other => anyhow::bail!("unexpected completed session response: {other:?}"),
        }
    }
    assert!(completed_result && completed_finished);
    drop(completed_sender);
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.owner_kind,
        OwnerKind::StandaloneTool
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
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
    Ok(())
}

async fn exercise_filesystem_tools(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    environment_state: &TestEnvironmentStateService,
    caller_component: &golem_common::model::component::ComponentDto,
    provider: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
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
    let definitions = metadata
        .tools
        .iter()
        .map(|definition| {
            assert!(definition.requires_filesystem);
            let name = definition
                .name()
                .expect("filesystem tool has a root command");
            (ToolName::try_from(name).unwrap(), definition.clone())
        })
        .collect::<BTreeMap<_, _>>();
    let mut deployment = ToolDeployment::new(context.account_id, &provider_component)
        .tools(metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    for bindings in deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    let mut denied_deployment = deployment.clone();
    for bindings in denied_deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.filesystem_access = ToolFilesystemAccess::Denied;
        }
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "filesystem-tools");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    let path = "workspace/filesystem-tools/notes.txt".to_string();

    let write = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(path.clone()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("one\r\ntwo\nthree".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(true),
            ),
        ]),
    )
    .await?;
    assert_eq!(
        write,
        SchemaValue::Record {
            fields: vec![SchemaValue::Enum { case: 0 }, SchemaValue::U64(14)]
        }
    );

    let read = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "read-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(path.clone()),
            ),
            {
                let (schema, value) = filesystem_optional_line(Some(2));
                ("start-line", schema, value)
            },
            {
                let (schema, value) = filesystem_optional_line(None);
                ("end-line", schema, value)
            },
            {
                let (schema, value) = filesystem_cursor_none();
                ("cursor", schema, value)
            },
        ]),
    )
    .await?;
    assert_eq!(
        read,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String("two\nthree".to_string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(2))),
                },
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(3))),
                },
                SchemaValue::Option { inner: None },
            ]
        }
    );

    let edit = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "edit-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(path.clone()),
            ),
            (
                "old-text",
                SchemaType::string(),
                SchemaValue::String("two\n".to_string()),
            ),
            (
                "new-text",
                SchemaType::string(),
                SchemaValue::String("TWO\r\n".to_string()),
            ),
        ]),
    )
    .await?;
    assert_eq!(
        edit,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::U64(1),
                SchemaValue::U64(14),
                SchemaValue::U64(15)
            ]
        }
    );

    let full_read = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "read-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(path.clone()),
            ),
            {
                let (schema, value) = filesystem_optional_line(None);
                ("start-line", schema, value)
            },
            {
                let (schema, value) = filesystem_optional_line(None);
                ("end-line", schema, value)
            },
            {
                let (schema, value) = filesystem_cursor_none();
                ("cursor", schema, value)
            },
        ]),
    )
    .await?;
    assert_eq!(
        full_read,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String("one\r\nTWO\r\nthree".to_string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(1))),
                },
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(3))),
                },
                SchemaValue::Option { inner: None },
            ]
        }
    );

    let root = "workspace/filesystem-tools".to_string();
    let ls = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(root.clone()),
            ),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "glob",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String("*.txt".to_string()))),
                },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
        ]),
    )
    .await?;
    assert_eq!(
        ls,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::List {
                    elements: vec![SchemaValue::Record {
                        fields: vec![
                            SchemaValue::String(path.clone()),
                            SchemaValue::Variant(VariantValuePayload {
                                case: 0,
                                payload: Some(Box::new(SchemaValue::U64(15))),
                            }),
                        ],
                    }],
                },
                SchemaValue::List {
                    elements: Vec::new(),
                },
                SchemaValue::Option { inner: None },
            ],
        }
    );

    let grep = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "grep",
        filesystem_tool_input(vec![
            ("path", SchemaType::string(), SchemaValue::String(root)),
            (
                "pattern",
                SchemaType::string(),
                SchemaValue::String("T.O".to_string()),
            ),
            (
                "mode",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::Enum { case: 1 })),
                },
            ),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "include-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: vec![SchemaValue::String("*.txt".to_string())],
                },
            ),
            (
                "exclude-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: Vec::new(),
                },
            ),
            (
                "case-insensitive",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    assert_eq!(
        grep,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::List {
                    elements: vec![SchemaValue::Record {
                        fields: vec![
                            SchemaValue::String(path.clone()),
                            SchemaValue::U64(2),
                            SchemaValue::String("TWO".to_string()),
                            SchemaValue::Bool(false),
                        ],
                    }],
                },
                SchemaValue::List {
                    elements: Vec::new(),
                },
                SchemaValue::Option { inner: None },
            ],
        }
    );

    let bounded_stream_probe: Vec<u64> = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "probe_bounded_wasi_stream",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(bounded_stream_probe, vec![4, 0, 4]);

    executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "prepare_filesystem_limit_fixtures",
            data_value!(),
        )
        .await?;
    let oversized_directory = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/filesystem-tools/oversized-directory".to_string()),
            ),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "glob",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
        ]),
    )
    .await?;
    let SchemaValue::Record { fields } = oversized_directory else {
        anyhow::bail!("oversized-directory ls returned a non-record result");
    };
    let [
        SchemaValue::List { elements: entries },
        SchemaValue::List {
            elements: diagnostics,
        },
        _,
    ] = fields.as_slice()
    else {
        anyhow::bail!("oversized-directory ls returned an unexpected result shape");
    };
    assert!(entries.is_empty());
    assert!(matches!(
        diagnostics.as_slice(),
        [SchemaValue::Record { fields }]
            if matches!(fields.get(1), Some(SchemaValue::Enum { case: 4 }))
    ));

    let bounded_read = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "grep",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/filesystem-tools/bounded-read.txt".to_string()),
            ),
            (
                "pattern",
                SchemaType::string(),
                SchemaValue::String("not-present".to_string()),
            ),
            (
                "mode",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "include-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: Vec::new(),
                },
            ),
            (
                "exclude-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: Vec::new(),
                },
            ),
            (
                "case-insensitive",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    assert!(matches!(
        bounded_read,
        SchemaValue::Record { fields }
            if matches!(fields.as_slice(), [
                SchemaValue::List { elements: matches },
                SchemaValue::List { elements: diagnostics },
                SchemaValue::Option { inner: Some(_) },
            ] if matches.is_empty() && diagnostics.is_empty())
    ));
    let bounded_grep_pages: Vec<u64> = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "filesystem_limit_roundtrip",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(bounded_grep_pages, vec![262_144, 4_097, 4, 0]);

    let stale = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "edit-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(path.clone()),
            ),
            (
                "old-text",
                SchemaType::string(),
                SchemaValue::String("outdated".to_string()),
            ),
            (
                "new-text",
                SchemaType::string(),
                SchemaValue::String("replacement".to_string()),
            ),
        ]),
    )
    .await?;
    assert_tool_error(stale, "stale-edit", "filesystem tool")?;

    let replace = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(path.clone()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("same same".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    assert_eq!(
        replace,
        SchemaValue::Record {
            fields: vec![SchemaValue::Enum { case: 1 }, SchemaValue::U64(9)]
        }
    );

    let ambiguous = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "edit-file",
        filesystem_tool_input(vec![
            ("path", SchemaType::string(), SchemaValue::String(path)),
            (
                "old-text",
                SchemaType::string(),
                SchemaValue::String("same".to_string()),
            ),
            (
                "new-text",
                SchemaType::string(),
                SchemaValue::String("different".to_string()),
            ),
        ]),
    )
    .await?;
    assert_tool_error(ambiguous, "ambiguous-edit", "filesystem tool")?;

    // "aa" occurs twice in "aaa" (at offsets 0 and 1), so the documented
    // unambiguous-edit contract requires rejecting this edit.
    let overlap_path = "workspace/filesystem-tools/overlap.txt".to_string();
    invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(overlap_path.clone()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("aaa".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(true),
            ),
        ]),
    )
    .await?;
    let overlapping = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "edit-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String(overlap_path),
            ),
            (
                "old-text",
                SchemaType::string(),
                SchemaValue::String("aa".to_string()),
            ),
            (
                "new-text",
                SchemaType::string(),
                SchemaValue::String("x".to_string()),
            ),
        ]),
    )
    .await?;
    assert_tool_error(overlapping, "ambiguous-edit", "filesystem tool")?;

    let traversal = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "read-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("../outside.txt".to_string()),
            ),
            {
                let (schema, value) = filesystem_optional_line(None);
                ("start-line", schema, value)
            },
            {
                let (schema, value) = filesystem_optional_line(None);
                ("end-line", schema, value)
            },
            {
                let (schema, value) = filesystem_cursor_none();
                ("cursor", schema, value)
            },
        ]),
    )
    .await?;
    assert_tool_error(traversal, "unsafe-path", "filesystem tool")?;

    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(denied_deployment),
    );
    let denied_worker = executor
        .start_agent(
            &caller_component.id,
            agent_key!("ToolStreamingCaller", "filesystem-tools-denied"),
        )
        .await?;
    let denied_fingerprint = executor
        .get_worker_metadata(&denied_worker)
        .await?
        .fingerprint;
    for tool_name in ["ls", "grep"] {
        let input = if tool_name == "ls" {
            filesystem_tool_input(vec![
                (
                    "path",
                    SchemaType::string(),
                    SchemaValue::String("workspace".to_string()),
                ),
                (
                    "max-depth",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "glob",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "limit",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "cursor",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
            ])
        } else {
            filesystem_tool_input(vec![
                (
                    "path",
                    SchemaType::string(),
                    SchemaValue::String("workspace".to_string()),
                ),
                (
                    "pattern",
                    SchemaType::string(),
                    SchemaValue::String("text".to_string()),
                ),
                (
                    "mode",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "max-depth",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "limit",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "cursor",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "include-globs",
                    SchemaType::list(SchemaType::string()),
                    SchemaValue::List {
                        elements: Vec::new(),
                    },
                ),
                (
                    "exclude-globs",
                    SchemaType::list(SchemaType::string()),
                    SchemaValue::List {
                        elements: Vec::new(),
                    },
                ),
                (
                    "case-insensitive",
                    SchemaType::bool(),
                    SchemaValue::Bool(false),
                ),
            ])
        };
        let denied = invoke_filesystem_tool(
            executor,
            &denied_worker.agent_id,
            denied_fingerprint,
            caller.clone(),
            &definitions,
            tool_name,
            input,
        )
        .await
        .expect_err("filesystem-disabled tool activation must fail");
        assert!(
            denied.to_string().contains("filesystemAccess is denied"),
            "filesystem-disabled '{tool_name}' failed for the wrong reason: {denied:?}"
        );
    }
    Ok(())
}

async fn exercise_guest_invoked_filesystem_tools(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    environment_state: &TestEnvironmentStateService,
    caller_component: &golem_common::model::component::ComponentDto,
    provider: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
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
    let mut deployment = ToolDeployment::new(context.account_id, &provider_component)
        .tools(metadata.tools)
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

    let evidence: Vec<String> = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_key!("ToolStreamingCaller", "filesystem-tools-guest"),
            "filesystem_tool_roundtrip",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        evidence,
        vec![
            "created",
            "14",
            "two\nthree",
            "2",
            "3",
            "none",
            "1",
            "14",
            "15",
            "workspace/guest-filesystem-tools/notes.txt:file:15:pages=5",
            "workspace/guest-filesystem-tools/notes.txt:2:TWO:matches=2:diagnostics=1:pages=3",
        ]
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_filesystem_tools_have_expected_behavior(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;

    exercise_filesystem_tools(
        &executor,
        deps,
        &context,
        &environment_state,
        &caller_component,
        filesystem_tools,
    )
    .await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_filesystem_discovery_reads_each_directory_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, filesystem_tools)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", filesystem_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let definitions = metadata
        .tools
        .iter()
        .map(|definition| {
            let name = definition
                .name()
                .expect("filesystem tool has a root command");
            (ToolName::try_from(name).unwrap(), definition.clone())
        })
        .collect::<BTreeMap<_, _>>();
    let mut deployment = ToolDeployment::new(context.account_id, &provider_component)
        .tools(metadata.tools)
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
    let agent_id = agent_key!("ToolStreamingCaller", "filesystem-discovery");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);

    // One call lists or searches the whole flat directory, so its oplog growth must follow the
    // number of names, not the number of names squared.
    let mut growth = Vec::new();
    for count in [20usize, 40] {
        let directory = format!("workspace/discovery-cost-{count}");
        for index in 0..count {
            write_filesystem_tool_file(
                &executor,
                &worker_id.agent_id,
                fingerprint,
                caller.clone(),
                &definitions,
                format!("{directory}/{index:02}.txt"),
            )
            .await?;
        }
        let (ls, ls_growth) = invoke_filesystem_tool_measuring_oplog(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            "ls",
            ls_tool_input(&directory, None, None, Some(500)),
        )
        .await?;
        let (grep, grep_growth) = invoke_filesystem_tool_measuring_oplog(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            "grep",
            grep_tool_input(&directory, "x", None, &[]),
        )
        .await?;
        for (tool_name, result) in [("ls", &ls), ("grep", &grep)] {
            let (items, diagnostics, more) = discovery_result_parts(result)?;
            assert!(
                items.len() == count && diagnostics.is_empty() && !more,
                "{tool_name} did not return all {count} files in one call: {result:?}"
            );
        }
        eprintln!(
            "FILESYSTEM_DISCOVERY_COST names={count} ls_oplog_entries={ls_growth} grep_oplog_entries={grep_growth}"
        );
        growth.push((ls_growth, grep_growth));
    }
    let [(small_ls, small_grep), (large_ls, large_grep)] = growth.as_slice() else {
        anyhow::bail!("expected two measured directories");
    };
    assert!(
        large_ls * 2 < small_ls * 5,
        "ls oplog growth went from {small_ls} entries for 20 names to {large_ls} for 40 names"
    );
    assert!(
        large_grep * 2 < small_grep * 5,
        "grep oplog growth went from {small_grep} entries for 20 names to {large_grep} for 40 names"
    );

    // One call examines at most 16,384 directory entries. A walk that reads the directory again
    // for each name runs out of them after 126 of these 130 names.
    let directory = "workspace/discovery-budget";
    for index in 0..130 {
        write_filesystem_tool_file(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            format!("{directory}/{index:03}.txt"),
        )
        .await?;
    }
    let (ls, ls_all_growth) = invoke_filesystem_tool_measuring_oplog(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(directory, None, None, Some(500)),
    )
    .await?;
    let (items, diagnostics, more) = discovery_result_parts(&ls)?;
    assert!(
        items.len() == 130 && diagnostics.is_empty() && !more,
        "ls did not return all 130 files in one call: {ls:?}"
    );
    let grep = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "grep",
        grep_tool_input(directory, "x", None, &["*.none"]),
    )
    .await?;
    let (matches, diagnostics, more) = discovery_result_parts(&grep)?;
    assert!(
        matches.is_empty() && diagnostics.is_empty() && !more,
        "grep did not walk all 130 names in one call: {grep:?}"
    );

    // `ls` reads the size only of a file that it returns.
    let (ls, ls_one_growth) = invoke_filesystem_tool_measuring_oplog(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(directory, None, Some("007.txt"), Some(500)),
    )
    .await?;
    let (items, diagnostics, more) = discovery_result_parts(&ls)?;
    assert!(
        items.len() == 1 && diagnostics.is_empty() && !more,
        "ls of one matching file returned {ls:?}"
    );
    assert!(
        ls_one_growth * 10 < ls_all_growth,
        "ls of 1 of 130 files grew the oplog by {ls_one_growth} entries, ls of all 130 by {ls_all_growth}"
    );

    // One call goes into `mid` and back to the listing of the root that it read before, and it
    // continues in the root after a subdirectory that it cannot read.
    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "prepare_filesystem_limit_fixtures",
            data_value!(),
        )
        .await?;
    let root = "workspace/filesystem-tools";
    for path in ["mid/x.txt", "z.txt"] {
        write_filesystem_tool_file(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            format!("{root}/{path}"),
        )
        .await?;
    }
    let oversized = format!("{root}/oversized-directory");
    let tree = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(root, Some(2), None, Some(500)),
    )
    .await?;
    let entry = |path: &str, size: Option<u64>| SchemaValue::Record {
        fields: vec![
            SchemaValue::String(format!("{root}/{path}")),
            SchemaValue::Variant(match size {
                Some(size) => VariantValuePayload {
                    case: 0,
                    payload: Some(Box::new(SchemaValue::U64(size))),
                },
                None => VariantValuePayload {
                    case: 1,
                    payload: None,
                },
            }),
        ],
    };
    let (entries, diagnostics, more) = discovery_result_parts(&tree)?;
    assert!(!more, "ls did not finish the tree in one call: {tree:?}");
    assert_eq!(
        entries,
        [
            entry("bounded-read.txt", Some(1024 * 1024)),
            entry("mid", None),
            entry("mid/x.txt", Some(1)),
            entry("oversized-directory", None),
            entry("z.txt", Some(1)),
        ]
    );
    assert!(
        is_only_directory_too_large(diagnostics, &oversized),
        "ls diagnostics: {diagnostics:?}"
    );
    let tree_matches = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "grep",
        grep_tool_input(root, "x", Some(2), &["mid/*.txt", "z.txt"]),
    )
    .await?;
    let line_match = |path: &str| SchemaValue::Record {
        fields: vec![
            SchemaValue::String(format!("{root}/{path}")),
            SchemaValue::U64(1),
            SchemaValue::String("x".to_string()),
            SchemaValue::Bool(false),
        ],
    };
    let (matches, diagnostics, more) = discovery_result_parts(&tree_matches)?;
    assert!(
        !more,
        "grep did not finish the tree in one call: {tree_matches:?}"
    );
    assert_eq!(matches, [line_match("mid/x.txt"), line_match("z.txt")]);
    assert!(
        is_only_directory_too_large(diagnostics, &oversized),
        "grep diagnostics: {diagnostics:?}"
    );

    // A replay runs each completed tool body again, and the body must claim the same durable
    // calls as when it was recorded.
    drop(executor);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let replayed_tree = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(root, Some(2), None, Some(500)),
    )
    .await?;
    assert_eq!(replayed_tree, tree);
    Ok(())
}

async fn write_filesystem_tool_file(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definitions: &BTreeMap<ToolName, golem_common::schema::tool::Tool>,
    path: String,
) -> anyhow::Result<()> {
    invoke_filesystem_tool_success(
        executor,
        worker_id,
        fingerprint,
        caller,
        definitions,
        "write-file",
        filesystem_tool_input(vec![
            ("path", SchemaType::string(), SchemaValue::String(path)),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("x".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(true),
            ),
        ]),
    )
    .await?;
    Ok(())
}

fn ls_tool_input(
    path: &str,
    max_depth: Option<u32>,
    glob: Option<&str>,
    limit: Option<u32>,
) -> TypedSchemaValue {
    filesystem_tool_input(vec![
        (
            "path",
            SchemaType::string(),
            SchemaValue::String(path.to_string()),
        ),
        {
            let (schema, value) = optional_u32(max_depth);
            ("max-depth", schema, value)
        },
        (
            "glob",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option {
                inner: glob.map(|glob| Box::new(SchemaValue::String(glob.to_string()))),
            },
        ),
        {
            let (schema, value) = optional_u32(limit);
            ("limit", schema, value)
        },
        (
            "cursor",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option { inner: None },
        ),
    ])
}

fn grep_tool_input(
    path: &str,
    pattern: &str,
    max_depth: Option<u32>,
    include_globs: &[&str],
) -> TypedSchemaValue {
    filesystem_tool_input(vec![
        (
            "path",
            SchemaType::string(),
            SchemaValue::String(path.to_string()),
        ),
        (
            "pattern",
            SchemaType::string(),
            SchemaValue::String(pattern.to_string()),
        ),
        (
            "mode",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option { inner: None },
        ),
        {
            let (schema, value) = optional_u32(max_depth);
            ("max-depth", schema, value)
        },
        {
            let (schema, value) = optional_u32(None);
            ("limit", schema, value)
        },
        (
            "cursor",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option { inner: None },
        ),
        (
            "include-globs",
            SchemaType::list(SchemaType::string()),
            SchemaValue::List {
                elements: include_globs
                    .iter()
                    .map(|glob| SchemaValue::String(glob.to_string()))
                    .collect(),
            },
        ),
        (
            "exclude-globs",
            SchemaType::list(SchemaType::string()),
            SchemaValue::List {
                elements: Vec::new(),
            },
        ),
        (
            "case-insensitive",
            SchemaType::bool(),
            SchemaValue::Bool(false),
        ),
    ])
}

/// Splits an `ls` or `grep` result into its items, its diagnostics, and whether it has a cursor.
fn discovery_result_parts(
    result: &SchemaValue,
) -> anyhow::Result<(&[SchemaValue], &[SchemaValue], bool)> {
    let SchemaValue::Record { fields } = result else {
        anyhow::bail!("discovery tool returned a non-record result: {result:?}");
    };
    let [
        SchemaValue::List { elements: items },
        SchemaValue::List {
            elements: diagnostics,
        },
        SchemaValue::Option { inner: cursor },
    ] = fields.as_slice()
    else {
        anyhow::bail!("discovery tool returned an unexpected result shape: {result:?}");
    };
    Ok((items, diagnostics, cursor.is_some()))
}

fn is_only_directory_too_large(diagnostics: &[SchemaValue], path: &str) -> bool {
    matches!(
        diagnostics,
        [SchemaValue::Record { fields }]
            if fields.first() == Some(&SchemaValue::String(path.to_string()))
                && matches!(fields.get(1), Some(SchemaValue::Enum { case: 4 }))
    )
}

async fn invoke_filesystem_tool_measuring_oplog(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definitions: &BTreeMap<ToolName, golem_common::schema::tool::Tool>,
    tool_name: &str,
    input: TypedSchemaValue,
) -> anyhow::Result<(SchemaValue, usize)> {
    executor.commit_oplog(worker_id).await?;
    let start = executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            OplogIndex::INITIAL,
        )
        .await?
        .last()
        .map_or(OplogIndex::INITIAL, |entry| entry.oplog_index.next());
    let result = invoke_filesystem_tool_success(
        executor,
        worker_id,
        fingerprint,
        caller,
        definitions,
        tool_name,
        input,
    )
    .await?;
    executor.commit_oplog(worker_id).await?;
    let growth = executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            start,
        )
        .await?
        .len();
    Ok((result, growth))
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_recursive_rm_removes_typescript_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("typescript_tools")] typescript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let mut deployment: Option<ToolDeploymentState> = None;
    for provider in [javascript_tools, typescript_tools] {
        let component = executor
            .component_dep(&context.default_environment_id, provider)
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
        let provider_deployment = ToolDeployment::new(context.account_id, &component)
            .tools(metadata.tools)
            .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
            .bound_to("ToolStreamingCaller")
            .build();
        if let Some(deployment) = &mut deployment {
            deployment
                .registered_tools
                .extend(provider_deployment.registered_tools);
            for (owner, bindings) in provider_deployment.tool_bindings {
                deployment
                    .tool_bindings
                    .entry(owner)
                    .or_default()
                    .extend(bindings);
            }
        } else {
            deployment = Some(provider_deployment);
        }
    }
    let mut deployment = deployment.unwrap();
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

    let mut failures = Vec::new();
    for (agent_name, remove) in [
        (
            "recursive-rm-sync",
            "fs.rmSync('candidate', { recursive: true, force: true }); verify();",
        ),
        (
            "recursive-rm-promises",
            "await require('node:fs/promises').rm('candidate', { recursive: true, force: true }); verify();",
        ),
    ] {
        let setup = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            "/workspace",
            vec![
                "-e",
                "const fs = require('node:fs'); fs.mkdirSync('src/nested', { recursive: true }); fs.writeFileSync('src/main.ts', 'export const main: number = 17;\\n'); fs.writeFileSync('src/nested/value.ts', 'export const value: number = 42;\\n');",
            ],
        )
        .await?;
        assert_eq!(setup.exit_code, 0, "setup: {setup:?}");

        let compilation = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "tsc",
            "/workspace",
            vec![
                "--pretty",
                "false",
                "--target",
                "es2022",
                "--module",
                "es2022",
                "--rootDir",
                "src",
                "--outDir",
                "candidate",
                "--noEmitOnError",
                "src/main.ts",
                "src/nested/value.ts",
            ],
        )
        .await?;
        assert_eq!(compilation.exit_code, 0, "compilation: {compilation:?}");

        let script = format!(
            r#"
const fs = require('node:fs');
const assert = require('node:assert/strict');
assert.equal(fs.readFileSync('candidate/main.js', 'utf8'), 'export const main = 17;\n');
assert.equal(fs.readFileSync('candidate/nested/value.js', 'utf8'), 'export const value = 42;\n');
console.log('compiled-output-readable');
function verify() {{
    assert.equal(fs.existsSync('candidate'), false);
    assert.equal(fs.readFileSync('src/nested/value.ts', 'utf8'), 'export const value: number = 42;\n');
    console.log('candidate-removed-source-preserved');
}}
{remove}
"#
        );
        let removal = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            "/workspace",
            vec!["-e", &script],
        )
        .await?;
        assert!(
            removal.stdout.starts_with(b"compiled-output-readable\n"),
            "output must be readable before removal: {removal:?}"
        );
        if removal.exit_code != 0
            || removal.stdout != b"compiled-output-readable\ncandidate-removed-source-preserved\n"
            || !removal.stderr.is_empty()
        {
            failures.push(format!(
                "{agent_name}: exit {}; stdout: {}; stderr: {}",
                removal.exit_code,
                String::from_utf8_lossy(&removal.stdout),
                String::from_utf8_lossy(&removal.stderr),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_eval_resolves_modules_from_working_directory(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let javascript_component = executor
        .component_dep(&context.default_environment_id, javascript_tools)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", javascript_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment = ToolDeployment::new(context.account_id, &javascript_component)
        .tools(metadata.tools)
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

    let agent_name = "node-eval-resolution";
    let fixture_source = r#"
const fs = require('node:fs');
for (const [dir, value] of [['/workspace', 'workspace'], ['/workspace/project', 'project']]) {
  fs.mkdirSync(`${dir}/node_modules/probe-package`, { recursive: true });
  fs.writeFileSync(`${dir}/node_modules/probe-package/package.json`, JSON.stringify({ name: 'probe-package', main: 'main.js' }));
  fs.writeFileSync(`${dir}/node_modules/probe-package/main.js`, `module.exports = 'package:${value}';\n`);
  fs.writeFileSync(`${dir}/local.js`, `module.exports = 'local:${value}';\n`);
}
fs.writeFileSync('/workspace/project/entry.js', "console.log([require('probe-package'), require('./local.js')].join(','));\n");
"#;
    let fixture = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace",
        vec!["-e", fixture_source],
    )
    .await?;
    assert_eq!(fixture.exit_code, 0, "fixture: {fixture:?}");

    let source = "console.log([require('probe-package'), require('./local'), require('node:path').basename(process.cwd())].join(','))";
    let mut failures = Vec::new();
    for (cwd, expected) in [
        (
            "/workspace",
            "package:workspace,local:workspace,workspace\n",
        ),
        (
            "/workspace/project",
            "package:project,local:project,project\n",
        ),
    ] {
        for flag in ["-e", "--eval"] {
            let result = invoke_cli_tool(
                &executor,
                &caller_component,
                agent_name,
                "node",
                cwd,
                vec![flag, source],
            )
            .await?;
            if result.exit_code != 0
                || result.stdout != expected.as_bytes()
                || !result.stderr.is_empty()
            {
                failures.push(format!(
                    "{flag} in {cwd}: exit {}; stdout: {}; stderr: {}",
                    result.exit_code,
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr),
                ));
            }
        }
    }
    for (cwd, source, expected) in [
        (
            "/workspace",
            "const require = 7; console.log(require)",
            "7\n",
        ),
        (
            "/workspace",
            "let require = 'shadowed'; console.log(require)",
            "shadowed\n",
        ),
        (
            "/workspace/project",
            "setTimeout(() => console.log(require('probe-package')), 20)",
            "package:project\n",
        ),
    ] {
        let result = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            cwd,
            vec!["-e", source],
        )
        .await?;
        if result.exit_code != 0
            || result.stdout != expected.as_bytes()
            || !result.stderr.is_empty()
        {
            failures.push(format!(
                "{source:?} in {cwd}: exit {}; stdout: {}; stderr: {}",
                result.exit_code,
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    let file = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace/project",
        vec!["entry.js"],
    )
    .await?;
    assert_eq!(file.exit_code, 0, "file: {file:?}");
    assert_eq!(file.stdout, b"package:project,local:project\n");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_and_npx_run_typescript(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let javascript_component = executor
        .component_dep(&context.default_environment_id, javascript_tools)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", javascript_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment = ToolDeployment::new(context.account_id, &javascript_component)
        .tools(metadata.tools)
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

    let agent_name = "node-typescript";
    let fixture_source = r##"
const fs = require('node:fs');
fs.mkdirSync('/workspace/plain', { recursive: true });
fs.mkdirSync('/workspace/installed/local-tsx', { recursive: true });
fs.writeFileSync('/workspace/plain/main.ts', [
  'enum Color { Red = "red" }',
  'const args: string[] = process.argv.slice(2);',
  'console.log(`${Color.Red}:${args.join(",")}`);',
  '',
].join('\n'));
fs.writeFileSync('/workspace/plain/main.mts', 'const value: number = await Promise.resolve(7);\nconsole.log(value);\n');
fs.writeFileSync('/workspace/installed/package.json', JSON.stringify({ name: 'installed', version: '1.0.0', private: true }));
fs.writeFileSync('/workspace/installed/main.ts', 'console.log("unused");\n');
fs.writeFileSync('/workspace/installed/local-tsx/package.json', JSON.stringify({
  name: 'tsx',
  version: '0.0.0-fixture',
  bin: { tsx: 'cli.js' }
}));
fs.writeFileSync(
  '/workspace/installed/local-tsx/cli.js',
  "#!/usr/bin/env node\nconsole.log('installed-tsx:' + process.argv.slice(2).join(','));\n",
  { mode: 0o755 }
);
"##;
    let fixture = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace",
        vec!["-e", fixture_source],
    )
    .await?;
    assert_eq!(fixture.exit_code, 0, "fixture: {fixture:?}");
    let install = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "npm",
        "/workspace/installed",
        vec![
            "install",
            "./local-tsx",
            "--offline",
            "--ignore-scripts",
            "--no-package-lock",
            "--no-audit",
            "--no-fund",
        ],
    )
    .await?;
    assert_eq!(
        install.exit_code,
        0,
        "npm install stderr: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    let typed_eval = "enum E { A = 'typed' } const parts: string[] = [E.A, 'eval']; console.log(parts.join('-'))";
    let typed_eval_with_return = "const n: number = await Promise.resolve(1); if (n) { console.log('early'); return } console.log('late')";
    // (tool, cwd, args, exit code, stdout, stderr)
    type Case<'a> = (&'a str, &'a str, Vec<&'a str>, i32, &'a str, &'a str);
    let cases: Vec<Case> = vec![
        (
            "node",
            "/workspace/plain",
            vec!["main.ts", "a", "b"],
            0,
            "red:a,b\n",
            "",
        ),
        ("node", "/workspace/plain", vec!["main.mts"], 0, "7\n", ""),
        (
            "node",
            "/workspace/plain",
            vec!["--experimental-strip-types", "--no-warnings", "main.ts"],
            0,
            "red:\n",
            "",
        ),
        (
            "node",
            "/workspace",
            vec!["-e", typed_eval],
            0,
            "typed-eval\n",
            "",
        ),
        (
            "node",
            "/workspace",
            vec!["--input-type=commonjs-typescript", "-e", typed_eval],
            0,
            "typed-eval\n",
            "",
        ),
        (
            "node",
            "/workspace",
            vec!["-e", typed_eval_with_return],
            0,
            "early\n",
            "",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["tsx", "main.ts", "x"],
            0,
            "red:x\n",
            "",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["-y", "tsx", "-e", typed_eval],
            0,
            "typed-eval\n",
            "",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["ts-node", "main.ts"],
            0,
            "red:\n",
            "npx ts-node (golem built-in): type checking is skipped; use the tsc tool to type-check.\n",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["ts-node", "-e", typed_eval, "--transpile-only"],
            0,
            "typed-eval\n",
            "npx ts-node (golem built-in): type checking is skipped; use the tsc tool to type-check.\n",
        ),
        (
            "npx",
            "/workspace/installed",
            vec!["--no-install", "tsx", "main.ts"],
            0,
            "installed-tsx:main.ts\n",
            "",
        ),
    ];
    let mut failures = Vec::new();
    for (tool, cwd, args, exit_code, stdout, stderr) in cases {
        let result = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            tool,
            cwd,
            args.clone(),
        )
        .await?;
        if result.exit_code != exit_code
            || result.stdout != stdout.as_bytes()
            || result.stderr != stderr.as_bytes()
        {
            failures.push(format!(
                "{tool} {args:?} in {cwd}: exit {}; stdout: {}; stderr: {}",
                result.exit_code,
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            ));
        }
    }

    // A SyntaxError thrown while the program runs must not rerun the source as TypeScript.
    let runtime_syntax_error = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace/plain",
        vec!["-e", "console.log('once'); JSON.parse('{')"],
    )
    .await?;
    if runtime_syntax_error.exit_code != 1
        || runtime_syntax_error.stdout != b"once\n"
        || !String::from_utf8_lossy(&runtime_syntax_error.stderr).contains("SyntaxError")
    {
        failures.push(format!("runtime SyntaxError: {runtime_syntax_error:?}"));
    }

    let failing: Vec<(&str, Vec<&str>, i32, &str)> = vec![
        (
            "node",
            vec!["--watch", "main.ts"],
            9,
            "node: bad option: --watch\n",
        ),
        (
            "node",
            vec!["--input-type=module", "-e", "console.log(1)"],
            9,
            "write the code to a .mjs file",
        ),
        (
            "npx",
            vec!["tsx", "--watch", "main.ts"],
            1,
            "npm install -D tsx",
        ),
    ];
    for (tool, args, exit_code, stderr) in failing {
        let result = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            tool,
            "/workspace/plain",
            args.clone(),
        )
        .await?;
        let actual = String::from_utf8_lossy(&result.stderr);
        if result.exit_code != exit_code || !actual.contains(stderr) || !result.stdout.is_empty() {
            failures.push(format!(
                "{tool} {args:?}: exit {}; stdout: {}; stderr: {actual}",
                result.exit_code,
                String::from_utf8_lossy(&result.stdout),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn typescript_guest_recursive_rm_removes_tool_created_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_ts_caller")] caller: &PrecompiledComponent,
    #[tagged_as("typescript_tools")] typescript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider = executor
        .component_dep(&context.default_environment_id, typescript_tools)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", typescript_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment = ToolDeployment::new(context.account_id, &provider)
        .tools(metadata.tools)
        .bound_to("TsToolStreamingCaller")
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
    let mut failures = Vec::new();
    for promises in [false, true] {
        let result = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_key!("TsToolStreamingCaller", format!("guest-rm-{promises}")),
                "recursiveRmToolOutput",
                data_value!(promises),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        if result != Ok("removed-output-source-preserved-recompiled".to_string()) {
            failures.push(format!("promises={promises}: {result:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

/// Node exits once only unreferenced timers remain. An HTTP response keeps the body alive until
/// the interval's internal clock read completes, then the runtime cancels the pending wait.
/// The next rebuild of the owner replays the completed body with that cancelled wait.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_unreferenced_timer_is_replayed_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let javascript_component = executor
        .component_dep(&context.default_environment_id, javascript_tools)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", javascript_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment = ToolDeployment::new(context.account_id, &javascript_component)
        .tools(metadata.tools)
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
    let agent_name = "node-unreferenced-timer";
    let worker_id = executor
        .start_agent(
            &caller_component.id,
            agent_key!("ToolStreamingCaller", agent_name),
        )
        .await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let script = format!(
        "setInterval(() => {{}}, 60_000).unref(); await fetch('http://{address}/'); console.log('done')"
    );
    let release_after_clock_read = async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (connection, _) = listener.accept().await?;
        let mut connection = BufReader::new(connection);
        loop {
            let mut line = String::new();
            anyhow::ensure!(
                connection.read_line(&mut line).await? != 0,
                "HTTP request ended early"
            );
            if line == "\r\n" {
                break;
            }
        }
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let completed_clock_read = entries.iter().any(|read| {
                let PublicOplogEntry::Start(start) = &read.entry else {
                    return false;
                };
                start.function_name.ends_with("monotonic-clock::now")
                    && entries.iter().any(|wait| {
                        Some(wait.oplog_index) == start.parent_start_index
                            && matches!(&wait.entry, PublicOplogEntry::Start(start)
                                if start.function_name.ends_with("monotonic-clock::wait-for"))
                    })
                    && entries.iter().any(|entry| {
                        matches!(&entry.entry, PublicOplogEntry::End(end)
                            if end.start_index == read.oplog_index)
                    })
            });
            if completed_clock_read {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        connection
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        Ok::<_, anyhow::Error>(())
    };
    let invocation = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace",
        vec!["-e", &script],
    );
    let (unreferenced, ()) = tokio::try_join!(invocation, async {
        tokio::time::timeout(Duration::from_secs(30), release_after_clock_read)
            .await
            .map_err(|_| anyhow::anyhow!("the interval's clock read did not complete"))?
    })?;
    drop(listener);
    assert_eq!(unreferenced.exit_code, 0, "{unreferenced:?}");
    assert_eq!(unreferenced.stdout, b"done\n");
    assert!(unreferenced.stderr.is_empty());

    executor.commit_oplog(&worker_id.agent_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let terminal_of = |start: OplogIndex| {
        oplog.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == start => Some("End"),
            PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == start => {
                Some("Cancelled")
            }
            _ => None,
        })
    };
    let waits = oplog
        .iter()
        .filter(|wait| {
            matches!(&wait.entry, PublicOplogEntry::Start(start)
                if start.function_name.ends_with("monotonic-clock::wait-for"))
        })
        .map(|wait| {
            let reads = oplog
                .iter()
                .filter(|read| {
                    matches!(&read.entry, PublicOplogEntry::Start(start)
                        if start.parent_start_index == Some(wait.oplog_index))
                })
                .map(|read| terminal_of(read.oplog_index))
                .collect::<Vec<_>>();
            (terminal_of(wait.oplog_index), reads)
        })
        .collect::<Vec<_>>();
    assert!(
        waits.contains(&(Some("Cancelled"), vec![Some("End")])),
        "the body must cancel the wait of its unreferenced interval after the wait's clock read: {waits:?}"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let next = tokio::time::timeout(
        Duration::from_secs(120),
        invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            "/workspace",
            vec!["-e", "console.log('replayed')"],
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("waited 120 s for the call after the restart"))??;
    assert_eq!(next.exit_code, 0, "{next:?}");
    assert_eq!(next.stdout, b"replayed\n");
    assert!(next.stderr.is_empty());
    assert_ne!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed
    );
    let errors = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
        .collect::<Vec<_>>();
    assert!(
        errors.is_empty(),
        "the replay of the earlier body must not fail: {errors:?}"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("10m")]
async fn builtin_javascript_and_typescript_tools_run_in_sidecars_and_reconstruct_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("typescript_tools")] typescript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;

    for (provider, tool, version, stdout) in [
        (javascript_tools, "node", "", ""),
        (javascript_tools, "npm", "10.9.9", "10.9.9\n"),
        (javascript_tools, "npx", "10.9.9", "10.9.9\n"),
        (typescript_tools, "tsc", "5.9.2", "Version 5.9.2\n"),
    ] {
        invoke_cli_tool_version(
            &executor,
            deps,
            &context,
            &environment_state,
            &caller_component,
            provider,
            tool,
            version,
            stdout,
        )
        .await?;
    }

    let javascript_component = executor
        .component_dep(&context.default_environment_id, javascript_tools)
        .store()
        .await?;
    let javascript_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", javascript_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let typescript_component = executor
        .component_dep(&context.default_environment_id, typescript_tools)
        .store()
        .await?;
    let typescript_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", typescript_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    // A shell passes its current directory through PWD, so every tool starts where a script is.
    for tool in javascript_metadata
        .tools
        .iter()
        .chain(&typescript_metadata.tools)
    {
        let cwd = tool.commands.nodes[0]
            .body
            .as_ref()
            .and_then(|body| body.options.iter().find(|option| option.long == "cwd"));
        assert_eq!(
            cwd.and_then(|option| option.env_var.as_deref()),
            Some("PWD"),
            "{:?}",
            tool.name()
        );
    }
    let mut deployment = ToolDeployment::new(context.account_id, &javascript_component)
        .tools(javascript_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    let typescript_deployment = ToolDeployment::new(context.account_id, &typescript_component)
        .tools(typescript_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    deployment
        .registered_tools
        .extend(typescript_deployment.registered_tools);
    for (owner, bindings) in typescript_deployment.tool_bindings {
        deployment
            .tool_bindings
            .entry(owner)
            .or_default()
            .extend(bindings);
    }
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

    let delayed_output = invoke_cli_tool(
        &executor,
        &caller_component,
        "node-delayed-output",
        "node",
        "/workspace",
        vec!["-e", "setTimeout(() => console.log('late'), 20)"],
    )
    .await?;
    assert_eq!(delayed_output.exit_code, 0);
    assert_eq!(delayed_output.stdout, b"late\n");
    assert!(delayed_output.stderr.is_empty());

    let immediate_exit = invoke_cli_tool(
        &executor,
        &caller_component,
        "node-immediate-exit",
        "node",
        "/workspace",
        vec!["-e", "process.exit(7); console.log('unexpected')"],
    )
    .await?;
    assert_eq!(immediate_exit.exit_code, 7);
    assert!(immediate_exit.stdout.is_empty());
    assert!(immediate_exit.stderr.is_empty());

    let behavior_agent = "js-ts-behavior";
    let npm_init = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec!["init", "-y", "--init-version=0.1.0"],
    )
    .await?;
    assert_eq!(
        npm_init.exit_code,
        0,
        "npm init stderr: {}",
        String::from_utf8_lossy(&npm_init.stderr)
    );
    let initialized = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "const m = JSON.parse(require('node:fs').readFileSync('package.json', 'utf8')); console.log([m.name, m.version, m.license, m.main].join(','))",
        ],
    )
    .await?;
    assert_eq!(initialized.exit_code, 0);
    assert_eq!(initialized.stdout, b"workspace,0.1.0,ISC,index.js\n");

    let fixture_source = r##"
const fs = require('node:fs');
fs.mkdirSync('local-pkg', { recursive: true });
fs.writeFileSync('package.json', JSON.stringify({
  name: 'builtin-tools-fixture',
  version: '1.0.0',
  private: true,
  scripts: { probe: "node -e \"console.log('npm-script-ok')\"" }
}));
fs.writeFileSync('local-pkg/package.json', JSON.stringify({
  name: 'local-tool',
  version: '1.0.0',
  bin: { 'local-tool': 'cli.js' }
}));
fs.writeFileSync(
  'local-pkg/cli.js',
  "#!/usr/bin/env node\nconsole.log('npx:' + process.argv.slice(2).join(','));\n",
  { mode: 0o755 }
);
fs.writeFileSync('valid.ts', 'const value: number = 42;\nconsole.log(value);\n');
fs.writeFileSync('invalid.ts', 'const value: number = "wrong";\n');
"##;
    let fixture = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec!["-e", fixture_source],
    )
    .await?;
    assert_eq!(
        fixture.exit_code,
        0,
        "fixture stdout: {}; stderr: {}",
        String::from_utf8_lossy(&fixture.stdout),
        String::from_utf8_lossy(&fixture.stderr)
    );
    assert!(fixture.stdout.is_empty());
    assert!(fixture.stderr.is_empty());

    let npm_install = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec![
            "install",
            "./local-pkg",
            "--offline",
            "--ignore-scripts",
            "--no-package-lock",
            "--no-audit",
            "--no-fund",
        ],
    )
    .await?;
    assert_eq!(
        npm_install.exit_code,
        0,
        "npm install stderr: {}",
        String::from_utf8_lossy(&npm_install.stderr)
    );

    let npm_script = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec!["run", "probe"],
    )
    .await?;
    assert_eq!(npm_script.exit_code, 0);
    assert!(String::from_utf8(npm_script.stdout)?.contains("npm-script-ok"));
    assert!(npm_script.stderr.is_empty());

    let npm_invalid = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec!["not-a-real-npm-command"],
    )
    .await?;
    assert_eq!(npm_invalid.exit_code, 1);
    assert!(String::from_utf8(npm_invalid.stdout)?.contains("Unknown command"));

    // A registry request goes through npm's agent, whose ignored createConnection hook makes the
    // runtime emit a transport warning that the npm tool keeps out of its output. The runtime warns
    // once per instance, so the request runs in an owner that has made no registry request yet.
    let registry = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let registry_url = format!("http://127.0.0.1:{}/", registry.local_addr()?.port());
    let registry_server = tokio::spawn(async move {
        axum::serve(
            registry,
            Router::new().route("/-/ping", get(|| async { "{}" })),
        )
        .await
    });
    let npm_ping = invoke_cli_tool(
        &executor,
        &caller_component,
        "js-ts-npm-registry",
        "npm",
        "/workspace",
        vec!["ping", "--registry", &registry_url],
    )
    .await?;
    registry_server.abort();
    let npm_ping_stderr = String::from_utf8(npm_ping.stderr)?;
    assert_eq!(npm_ping.exit_code, 0, "npm ping stderr: {npm_ping_stderr}");
    assert!(
        !npm_ping_stderr.contains("WASM_RQUICKJS_HTTP_AGENT_TRANSPORT"),
        "{npm_ping_stderr}"
    );

    exercise_npm_lifecycle_completion(&executor, &caller_component).await?;

    let npx = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "npx",
        "/workspace",
        vec!["--no-install", "local-tool", "one", "two"],
    )
    .await?;
    assert_eq!(npx.exit_code, 0);
    assert_eq!(npx.stdout, b"npx:one,two\n");
    assert!(npx.stderr.is_empty());

    let tsc_success = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--pretty", "false", "--target", "es2022", "--module", "commonjs", "--outDir", "dist",
            "valid.ts",
        ],
    )
    .await?;
    assert_eq!(
        tsc_success.exit_code,
        0,
        "tsc stderr: {}",
        String::from_utf8_lossy(&tsc_success.stderr)
    );
    assert!(tsc_success.stdout.is_empty());

    let tsc_failure = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec!["--pretty", "false", "--noEmit", "invalid.ts"],
    )
    .await?;
    assert_ne!(tsc_failure.exit_code, 0);
    assert!(String::from_utf8(tsc_failure.stdout)?.contains("error TS2322"));

    // The inspector facade completes synchronously. The compiler must stop at
    // its first exit instead of falling through to parse build flags again.
    let tsc_build_config = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "require('node:fs').writeFileSync('tsconfig.json', JSON.stringify({compilerOptions:{skipLibCheck:true,outDir:'build'},files:['valid.ts']}))",
        ],
    )
    .await?;
    assert_eq!(tsc_build_config.exit_code, 0);
    let tsc_build = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--build",
            "--generateCpuProfile",
            "profile.json",
            "--pretty",
            "false",
        ],
    )
    .await?;
    assert_eq!(tsc_build.exit_code, 0);
    assert!(tsc_build.stdout.is_empty());
    assert!(tsc_build.stderr.is_empty());

    // Each invocation evaluates a fresh compiler, so incremental builds rely only on the build
    // information and output timestamps persisted by earlier invocations.
    let tsc_build_unchanged = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--build",
            "--verbose",
            "--listEmittedFiles",
            "--pretty",
            "false",
        ],
    )
    .await?;
    let tsc_build_unchanged_stdout = String::from_utf8(tsc_build_unchanged.stdout)?;
    assert_eq!(tsc_build_unchanged.exit_code, 0);
    assert!(
        tsc_build_unchanged_stdout.contains("is up to date"),
        "{tsc_build_unchanged_stdout}"
    );
    assert!(
        !tsc_build_unchanged_stdout.contains("TSFILE:"),
        "{tsc_build_unchanged_stdout}"
    );
    let tsc_source_change = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "require('node:fs').appendFileSync('valid.ts', 'export const changed = true;\\n')",
        ],
    )
    .await?;
    assert_eq!(tsc_source_change.exit_code, 0);
    let tsc_build_changed = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--build",
            "--verbose",
            "--listEmittedFiles",
            "--pretty",
            "false",
        ],
    )
    .await?;
    let tsc_build_changed_stdout = String::from_utf8(tsc_build_changed.stdout)?;
    assert_eq!(tsc_build_changed.exit_code, 0);
    assert!(
        tsc_build_changed_stdout.contains("is out of date"),
        "{tsc_build_changed_stdout}"
    );
    assert!(
        tsc_build_changed_stdout.contains("TSFILE: /workspace/build/valid.js"),
        "{tsc_build_changed_stdout}"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let reconstructed = invoke_cli_tool(
        &executor,
        &caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "const fs = require('node:fs'); console.log(fs.readFileSync('dist/valid.js', 'utf8').includes('const value = 42'))",
        ],
    )
    .await?;
    assert_eq!(reconstructed.exit_code, 0);
    assert_eq!(reconstructed.stdout, b"true\n");
    assert!(reconstructed.stderr.is_empty());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_tool_persists_local_workflow_across_invocations_and_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let filesystem_component = executor
        .component_dep(&context.default_environment_id, filesystem_tools)
        .store()
        .await?;
    let git_component = executor
        .component_dep(&context.default_environment_id, git_tool)
        .store()
        .await?;
    let filesystem_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", filesystem_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_definition = git_metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("git"))
        .expect("git component exports the git tool")
        .clone();
    let filesystem_definitions = filesystem_metadata
        .tools
        .iter()
        .map(|definition| {
            (
                ToolName::try_from(definition.name().unwrap()).unwrap(),
                definition.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();

    let mut deployment = ToolDeployment::new(context.account_id, &git_component)
        .tools(git_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    let filesystem_deployment = ToolDeployment::new(context.account_id, &filesystem_component)
        .tools(filesystem_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    deployment
        .registered_tools
        .extend(filesystem_deployment.registered_tools);
    for (owner, bindings) in filesystem_deployment.tool_bindings {
        deployment
            .tool_bindings
            .entry(owner)
            .or_default()
            .extend(bindings);
    }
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

    let agent_id = agent_key!("ToolStreamingCaller", "git-tool-lifecycle");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    let cwd = string_list(&["/workspace/repo"]);

    // Optional arguments reach git from a command line both when given and when left out.
    invoke_git_tool_argv_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        &["init", "-b", "main", "workspace/repo"],
    )
    .await?;
    for (key, value) in [
        ("user.name", "Integration Test"),
        ("user.email", "integration@example.com"),
    ] {
        invoke_git_tool_success(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &git_definition,
            "config",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("key", SchemaValue::String(key.to_string())),
                ("value", optional_string(Some(value))),
                ("local", SchemaValue::Bool(true)),
            ]),
        )
        .await?;
    }
    invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/hello.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("hello\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "add",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&["hello.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let commit = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "commit",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("message", string_list(&["initial"])),
            ("author", optional_string(None)),
            ("allow-empty", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: commit_fields,
    }) = commit
    else {
        anyhow::bail!("git commit returned an unexpected result")
    };
    let SchemaValue::String(commit_oid) = &commit_fields[0] else {
        anyhow::bail!("git commit did not return an object id")
    };
    assert_eq!(commit_oid.len(), 40);

    invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/hello.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("index\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "add",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&["hello.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/hello.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("worktree\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;

    let index_before_restart = executor
        .get_file_contents(&worker_id, "/workspace/repo/.git/index")
        .await?;

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/.git/index")
            .await?,
        index_before_restart,
        "completed replay must preserve the exact staged index"
    );
    let config = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "config",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("key", SchemaValue::String("user.name".to_string())),
            ("value", optional_string(None)),
            ("local", SchemaValue::Bool(true)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: config_fields,
    }) = config
    else {
        anyhow::bail!("git config returned an unexpected result")
    };
    assert_eq!(
        config_fields[0],
        SchemaValue::String("user.name".to_string())
    );
    assert_eq!(config_fields[1], optional_string(Some("Integration Test")));
    assert_eq!(config_fields[2], SchemaValue::Option { inner: None });
    assert_eq!(config_fields[3], SchemaValue::Bool(false));

    let status = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "status",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&[])),
            ("short", SchemaValue::Bool(false)),
            ("porcelain", SchemaValue::String("v1".to_string())),
            ("null", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: status_fields,
    }) = status
    else {
        anyhow::bail!("git status returned an unexpected result")
    };
    let SchemaValue::List { elements } = &status_fields[0] else {
        anyhow::bail!("git status did not return an entry list")
    };
    assert_eq!(elements.len(), 1);
    let SchemaValue::Record {
        fields: status_entry_fields,
    } = &elements[0]
    else {
        anyhow::bail!("git status did not return a status entry")
    };
    assert_eq!(
        status_entry_fields[0],
        SchemaValue::String("hello.txt".to_string())
    );
    assert_eq!(
        status_entry_fields[3],
        SchemaValue::String("MM".to_string())
    );
    let head: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/HEAD"),
        )
        .await?
        .into_typed()?;
    assert_eq!(head, "ref: refs/heads/main\n");
    let branch_tip: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/refs/heads/main"),
        )
        .await?
        .into_typed()?;
    assert_eq!(branch_tip.trim(), commit_oid);

    let log = invoke_git_tool_argv_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        &["-C", "/workspace/repo", "log", "-n", "1", "--oneline"],
    )
    .await?;
    let Some(SchemaValue::Record { fields: log_fields }) = log else {
        anyhow::bail!("git log returned an unexpected result")
    };
    assert_eq!(
        log_fields[1],
        SchemaValue::String(format!("{} initial\n", &commit_oid[..7]))
    );

    let cached_diff = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "diff",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("from", optional_string(None)),
            ("to", optional_string(None)),
            ("paths", string_list(&["hello.txt"])),
            ("unified", SchemaValue::F64(3.0)),
            ("cached", SchemaValue::Bool(true)),
            ("name-only", SchemaValue::Bool(false)),
            ("stat", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: cached_diff_fields,
    }) = cached_diff
    else {
        anyhow::bail!("git diff --cached returned an unexpected result")
    };
    let SchemaValue::String(cached_patch) = &cached_diff_fields[0] else {
        anyhow::bail!("git diff --cached did not return a patch")
    };
    assert!(cached_patch.contains("-hello\n+index"));

    let diff = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "diff",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("from", optional_string(None)),
            ("to", optional_string(None)),
            ("paths", string_list(&["hello.txt"])),
            ("unified", SchemaValue::F64(3.0)),
            ("cached", SchemaValue::Bool(false)),
            ("name-only", SchemaValue::Bool(false)),
            ("stat", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: diff_fields,
    }) = diff
    else {
        anyhow::bail!("git diff returned an unexpected result")
    };
    let SchemaValue::String(patch) = &diff_fields[0] else {
        anyhow::bail!("git diff did not return a patch")
    };
    assert!(patch.contains("-index\n+worktree"));

    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "checkout",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("new-branch", optional_string(Some("persisted-state"))),
            ("detach", SchemaValue::Bool(false)),
            ("ref", optional_string(None)),
            ("paths", string_list(&[])),
        ]),
    )
    .await?;
    let feature_head: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/HEAD"),
        )
        .await?
        .into_typed()?;
    assert_eq!(feature_head, "ref: refs/heads/persisted-state\n");
    let preserved_worktree: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/hello.txt"),
        )
        .await?
        .into_typed()?;
    assert_eq!(preserved_worktree, "worktree\n");

    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "checkout",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("new-branch", optional_string(None)),
            ("detach", SchemaValue::Bool(false)),
            ("ref", optional_string(None)),
            ("paths", string_list(&["hello.txt"])),
        ]),
    )
    .await?;
    let restored: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/hello.txt"),
        )
        .await?
        .into_typed()?;
    assert_eq!(restored, "index\n");

    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "checkout",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("new-branch", optional_string(None)),
            ("detach", SchemaValue::Bool(false)),
            ("ref", optional_string(Some("main"))),
            ("paths", string_list(&[])),
        ]),
    )
    .await?;
    let main_head: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/HEAD"),
        )
        .await?
        .into_typed()?;
    assert_eq!(main_head, "ref: refs/heads/main\n");
    Ok(())
}

struct GitToolHarness {
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    caller_component: golem_common::model::component::ComponentDto,
    worker_id: golem_common::model::OwnedAgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    git_definition: golem_common::schema::tool::Tool,
    filesystem_definitions: BTreeMap<ToolName, golem_common::schema::tool::Tool>,
}

async fn start_git_tool_harness(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    filesystem_tools: &PrecompiledComponent,
    git_tool: &PrecompiledComponent,
    instance_name: &str,
) -> anyhow::Result<GitToolHarness> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let filesystem_component = executor
        .component_dep(&context.default_environment_id, filesystem_tools)
        .store()
        .await?;
    let git_component = executor
        .component_dep(&context.default_environment_id, git_tool)
        .store()
        .await?;
    let filesystem_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", filesystem_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_definition = git_metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("git"))
        .expect("git component exports the git tool")
        .clone();
    let filesystem_definitions = filesystem_metadata
        .tools
        .iter()
        .map(|definition| {
            (
                ToolName::try_from(definition.name().unwrap()).unwrap(),
                definition.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();

    let mut deployment = ToolDeployment::new(context.account_id, &git_component)
        .tools(git_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    let filesystem_deployment = ToolDeployment::new(context.account_id, &filesystem_component)
        .tools(filesystem_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    deployment
        .registered_tools
        .extend(filesystem_deployment.registered_tools);
    for (owner, bindings) in filesystem_deployment.tool_bindings {
        deployment
            .tool_bindings
            .entry(owner)
            .or_default()
            .extend(bindings);
    }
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

    let agent_id = agent_key!("ToolStreamingCaller", instance_name);
    let worker_id = executor.start_agent(&caller_component.id, agent_id).await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    Ok(GitToolHarness {
        context,
        environment_state,
        executor,
        caller_component,
        worker_id,
        fingerprint,
        caller,
        git_definition,
        filesystem_definitions,
    })
}

async fn initialize_git_harness(harness: &GitToolHarness, branch: &str) -> anyhow::Result<()> {
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "init",
        BTreeMap::from([
            ("working-directory", string_list(&[])),
            ("cwd", SchemaValue::String("/".to_string())),
            ("directory", optional_string(Some("workspace/repo"))),
            ("initial-branch", optional_string(Some(branch))),
        ]),
    )
    .await?;
    for (key, value) in [
        ("user.name", "Recovery Test"),
        ("user.email", "recovery@example.com"),
    ] {
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "config",
            BTreeMap::from([
                ("working-directory", string_list(&["/workspace/repo"])),
                ("cwd", SchemaValue::String("/".to_string())),
                ("key", SchemaValue::String(key.to_string())),
                ("value", optional_string(Some(value))),
                ("local", SchemaValue::Bool(true)),
            ]),
        )
        .await?;
    }
    Ok(())
}

fn git_commit_oid(value: Option<SchemaValue>) -> anyhow::Result<String> {
    let Some(SchemaValue::Record { fields }) = value else {
        anyhow::bail!("git commit returned an unexpected result")
    };
    let Some(SchemaValue::String(oid)) = fields.first() else {
        anyhow::bail!("git commit did not return an object id")
    };
    Ok(oid.clone())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_tool_serializes_filesystem_calls_and_cancels_queued_mutation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-tool-concurrency",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let cwd = string_list(&["/workspace/repo"]);
    let cancelled_key = IdempotencyKey::fresh();
    let cancelled_id = harness
        .executor
        .finalized_invocation_key(
            &harness.worker_id.agent_id,
            &golem_common::model::InvocationRequestKey::Internal(cancelled_key.clone()),
            "tool:git/config",
        )
        .await?;

    {
        let mut active_git_gate = harness
            .executor
            .gate_next_entity_body_start(&harness.worker_id.agent_id);
        let active_git = invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "status",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("paths", string_list(&[])),
                ("short", SchemaValue::Bool(true)),
                ("porcelain", SchemaValue::String("v1".to_string())),
                ("null", SchemaValue::Bool(false)),
            ]),
        );
        tokio::pin!(active_git);
        tokio::select! {
            () = active_git_gate.entered() => {}
            result = &mut active_git => anyhow::bail!("gated git status settled before entering its body: {result:?}"),
        }

        let filesystem_write = invoke_filesystem_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.filesystem_definitions,
            "write-file",
            filesystem_tool_input(vec![
                (
                    "path",
                    SchemaType::string(),
                    SchemaValue::String("workspace/repo/serialized.txt".to_string()),
                ),
                (
                    "content",
                    SchemaType::string(),
                    SchemaValue::String("serialized\n".to_string()),
                ),
                (
                    "create-parent-directories",
                    SchemaType::bool(),
                    SchemaValue::Bool(false),
                ),
            ]),
        );
        tokio::pin!(filesystem_write);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut filesystem_write)
                .await
                .is_err(),
            "filesystem tool must wait behind a filesystem-capable Git body on the same owner"
        );

        let cancelled_config = invoke_git_tool_success_with_key(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            cancelled_key.clone(),
            harness.caller.clone(),
            &harness.git_definition,
            "config",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("key", SchemaValue::String("user.name".to_string())),
                ("value", optional_string(Some("Cancelled Name"))),
                ("local", SchemaValue::Bool(true)),
            ]),
        );
        tokio::pin!(cancelled_config);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut cancelled_config)
                .await
                .is_err(),
            "queued Git config must remain pending behind the active Git body"
        );
        assert!(
            harness
                .executor
                .cancel_invocation(&harness.worker_id, &cancelled_id)
                .await?,
            "queued Git invocation must be cancellable"
        );
        active_git_gate.release();
        active_git.await?;
        filesystem_write.await?;
    }

    let oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().any(|entry| {
        matches!(
            &entry.entry,
            PublicOplogEntry::CancelPendingInvocation(params)
                if params.invocation_id == cancelled_id
        )
    }));
    assert_eq!(
        harness
            .executor
            .get_file_contents(&harness.worker_id, "/workspace/repo/serialized.txt")
            .await?
            .as_ref(),
        b"serialized\n"
    );
    let config = invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller,
        &harness.git_definition,
        "config",
        BTreeMap::from([
            ("working-directory", cwd),
            ("cwd", SchemaValue::String("/".to_string())),
            ("key", SchemaValue::String("user.name".to_string())),
            ("value", optional_string(None)),
            ("local", SchemaValue::Bool(true)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record { fields }) = config else {
        anyhow::bail!("git config after cancellation returned an unexpected result")
    };
    assert_eq!(fields[1], optional_string(Some("Recovery Test")));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_tool_commit_recovers_after_body_before_terminal_and_owners_are_isolated(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-tool-crash",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let cwd = string_list(&["/workspace/repo"]);

    let baseline_oid = git_commit_oid(
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "commit",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("message", string_list(&["baseline"])),
                ("author", optional_string(None)),
                ("allow-empty", SchemaValue::Bool(true)),
            ]),
        )
        .await?,
    )?;
    invoke_filesystem_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/recovered.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("recovered\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "add",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&["recovered.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;

    let mut completion = harness
        .executor
        .gate_next_live_entity_body_completion(&harness.worker_id.agent_id, "git");
    let key = IdempotencyKey::fresh();
    {
        let mut commit = Box::pin(invoke_git_tool_success_with_key(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            key.clone(),
            harness.caller.clone(),
            &harness.git_definition,
            "commit",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("message", string_list(&["survives terminal crash"])),
                ("author", optional_string(None)),
                ("allow-empty", SchemaValue::Bool(false)),
            ]),
        ));
        tokio::select! {
            () = completion.entered() => {}
            result = &mut commit => anyhow::bail!("git commit settled before its completion checkpoint: {result:?}"),
        }
        harness
            .executor
            .commit_oplog(&harness.worker_id.agent_id)
            .await?;
    }
    let oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    let entity_start = oplog
        .iter()
        .rev()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("Git commit has an entity Start");
    assert!(oplog.iter().all(|entry| {
        !matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == entity_start)
            && !matches!(&entry.entry, PublicOplogEntry::Cancelled(params) if params.start_index == entity_start)
    }));

    harness
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    drop(completion);
    let GitToolHarness {
        context,
        environment_state,
        executor,
        caller_component,
        worker_id,
        fingerprint,
        caller,
        git_definition,
        filesystem_definitions,
    } = harness;
    drop(executor);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state),
            ..Default::default()
        },
    )
    .await?;
    let recovered_oid = git_commit_oid(
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            invoke_git_tool_success_with_key(
                &executor,
                &worker_id.agent_id,
                fingerprint,
                key,
                caller.clone(),
                &git_definition,
                "commit",
                BTreeMap::from([
                    ("working-directory", cwd.clone()),
                    ("cwd", SchemaValue::String("/".to_string())),
                    ("message", string_list(&["survives terminal crash"])),
                    ("author", optional_string(None)),
                    ("allow-empty", SchemaValue::Bool(false)),
                ]),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Git commit recovery timed out"))??,
    )?;
    let recovered_ref = String::from_utf8(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/.git/refs/heads/main")
            .await?
            .to_vec(),
    )?;
    assert_eq!(recovered_oid, recovered_ref.trim());
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/recovered.txt")
            .await?
            .as_ref(),
        b"recovered\n"
    );
    let log = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "log",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("ref", optional_string(None)),
            ("max-count", SchemaValue::F64(2.0)),
            ("oneline", SchemaValue::Bool(true)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record { fields: log_fields }) = log else {
        anyhow::bail!("git log returned an unexpected result")
    };
    let SchemaValue::List { elements } = &log_fields[0] else {
        anyhow::bail!("git log did not return commits")
    };
    assert_eq!(elements.len(), 2);
    let commit_oids = elements
        .iter()
        .map(|entry| match entry {
            SchemaValue::Record { fields } => match &fields[0] {
                SchemaValue::String(oid) => Ok(oid.as_str()),
                _ => anyhow::bail!("log entry did not contain an object id"),
            },
            _ => anyhow::bail!("log entry was not a record"),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(commit_oids, [recovered_oid.as_str(), baseline_oid.as_str()]);

    let isolated_id = agent_key!("ToolStreamingCaller", "git-tool-other-owner");
    let isolated_worker = executor
        .start_agent(&caller_component.id, isolated_id)
        .await?;
    let isolated_fingerprint = executor
        .get_worker_metadata(&isolated_worker)
        .await?
        .fingerprint;
    invoke_git_tool_success(
        &executor,
        &isolated_worker.agent_id,
        isolated_fingerprint,
        caller.clone(),
        &git_definition,
        "init",
        BTreeMap::from([
            ("working-directory", string_list(&[])),
            ("cwd", SchemaValue::String("/".to_string())),
            ("directory", optional_string(Some("workspace/repo"))),
            ("initial-branch", optional_string(Some("isolated"))),
        ]),
    )
    .await?;
    invoke_filesystem_tool_success(
        &executor,
        &isolated_worker.agent_id,
        isolated_fingerprint,
        caller,
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/isolated.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("isolated\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    assert!(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/isolated.txt")
            .await
            .is_err()
    );
    assert!(
        executor
            .get_file_contents(&isolated_worker, "/workspace/repo/recovered.txt")
            .await
            .is_err()
    );
    Ok(())
}

#[test]
async fn builtin_git_tool_runtime_provides_wasi_http(
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let engine = Engine::new(&create_wasmtime_config_without_fs_cache())?;
    let component = Component::from_file(
        &engine,
        deps.component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
    )?;
    let imports = component
        .component_type()
        .imports(&engine)
        .map(|(name, _)| name.to_string())
        .collect::<Vec<_>>();

    assert!(
        imports.iter().any(|name| name.starts_with("wasi:http/")),
        "Git tool must import wasi:http for all future network transport; imports: {imports:?}"
    );
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
        false,
        true,
    )
    .await?;
    let definition = metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("git"))
        .expect("git component exports the git tool");
    let fetch = definition
        .command_index_by_path(&["fetch".to_string()])
        .expect("git exports fetch");
    let annotations = definition.commands.nodes[fetch]
        .body
        .as_ref()
        .expect("fetch has a body")
        .annotations
        .as_ref()
        .expect("fetch has annotations");
    assert!(
        annotations.destructive,
        "fetch can prune refs or forcibly replace branch and tag refs"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn git_network_probe_transfers_authenticated_pack_over_wasi_http(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("git_network_probe")] probe: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use base64::Engine as _;

    #[derive(FromSchema)]
    struct Prepared {
        oid: String,
        pack: String,
    }
    #[derive(FromSchema)]
    struct Transferred {
        oid: String,
        contents: String,
    }

    fn pkt_line(payload: &str) -> String {
        format!("{:04x}{payload}", payload.len() + 4)
    }

    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, TestExecutorOverrides::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, probe)
        .store()
        .await?;
    let agent_id = agent_key!("GitNetworkProbe", "web-transport");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let prepared: Prepared = executor
        .invoke_and_await_agent(&component, &agent_id, "prepare", data_value!())
        .await?
        .into_typed()?;
    let oid = prepared.oid;
    let mut transfer = pkt_line("NAK\n").into_bytes();
    let pack = base64::engine::general_purpose::STANDARD.decode(prepared.pack)?;
    transfer.extend(format!("{:04x}", pack.len() + 5).into_bytes());
    transfer.push(1);
    transfer.extend(pack);
    transfer.extend(b"0000");
    let advertisement = format!(
        "{}0000{}{}0000",
        pkt_line("# service=git-upload-pack\n"),
        pkt_line(&format!(
            "{oid} HEAD\0symref=HEAD:refs/heads/main side-band-64k agent=golem-test\n"
        )),
        pkt_line(&format!("{oid} refs/heads/main\n"))
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let expected_want = format!("want {oid}");
    let pushed = Arc::new(std::sync::Mutex::new(None::<(String, Vec<u8>)>));
    let pushed_for_discovery = pushed.clone();
    let pushed_for_download = pushed.clone();
    let pushed_for_upload = pushed.clone();
    let interrupted_push_requests = Arc::new(AtomicUsize::new(0));
    let interrupted_push_requests_for_server = interrupted_push_requests.clone();
    let recovery_downloads = Arc::new(AtomicUsize::new(0));
    let recovery_downloads_for_server = recovery_downloads.clone();
    let recovery_started = Arc::new(tokio::sync::Notify::new());
    let recovery_started_for_server = recovery_started.clone();
    let cancelled_started = Arc::new(tokio::sync::Notify::new());
    let cancelled_started_for_server = cancelled_started.clone();
    let recovery_disposed = tokio_util::sync::CancellationToken::new();
    let recovery_disposed_for_server = recovery_disposed.clone();
    let cancelled_disposed = tokio_util::sync::CancellationToken::new();
    let cancelled_disposed_for_server = cancelled_disposed.clone();
    let server = tokio::spawn(async move {
        let route = Router::new()
            .route(
                "/{repository}/info/refs",
                get(move |request: Request| {
                    let advertisement = advertisement.clone();
                    let pushed = pushed_for_discovery.clone();
                    async move {
                        let expected = request
                            .uri()
                            .path()
                            .starts_with("/authenticated.git/")
                            .then_some("Bearer transport-test-token");
                        assert_eq!(
                            request
                                .headers()
                                .get("authorization")
                                .map(|value| value.to_str().unwrap()),
                            expected
                        );
                        if request.uri().query() == Some("service=git-receive-pack") {
                            let receive = format!(
                                "{}0000{}0000",
                                pkt_line("# service=git-receive-pack\n"),
                                pkt_line(&format!(
                                    "{} refs/heads/main\0report-status side-band-64k delete-refs atomic\n",
                                    "0".repeat(40)
                                )),
                            );
                            return Response::builder()
                                .header(
                                    "content-type",
                                    "application/x-git-receive-pack-advertisement",
                                )
                                .body(Body::from(receive))
                                .unwrap();
                        }
                        assert_eq!(request.uri().query(), Some("service=git-upload-pack"));
                        let advertisement = if request.uri().path().starts_with("/pushed.git/") {
                            let pushed = pushed.lock().unwrap();
                            let (oid, _) = pushed.as_ref().expect("push must have uploaded a pack");
                            format!(
                                "{}0000{}{}0000",
                                pkt_line("# service=git-upload-pack\n"),
                                pkt_line(&format!(
                                    "{oid} HEAD\0symref=HEAD:refs/heads/fresh side-band-64k\n"
                                )),
                                pkt_line(&format!("{oid} refs/heads/fresh\n")),
                            )
                        } else {
                            advertisement
                        };
                        Response::builder()
                            .header(
                                "content-type",
                                "application/x-git-upload-pack-advertisement",
                            )
                            .body(Body::from(advertisement))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/{repository}/git-upload-pack",
                post(move |request: Request| {
                    let transfer = transfer.clone();
                    let expected_want = expected_want.clone();
                    let pushed = pushed_for_download.clone();
                    let recovery_downloads = recovery_downloads_for_server.clone();
                    let recovery_started = recovery_started_for_server.clone();
                    let cancelled_started = cancelled_started_for_server.clone();
                    let recovery_disposed = recovery_disposed_for_server.clone();
                    let cancelled_disposed = cancelled_disposed_for_server.clone();
                    async move {
                        let downloading_push = request.uri().path().starts_with("/pushed.git/");
                        let recovering = request.uri().path().starts_with("/recover.git/");
                        let cancelling = request.uri().path().starts_with("/cancelled.git/");
                        let expected = request
                            .uri()
                            .path()
                            .starts_with("/authenticated.git/")
                            .then_some("Bearer transport-test-token");
                        assert_eq!(
                            request
                                .headers()
                                .get("authorization")
                                .map(|value| value.to_str().unwrap()),
                            expected
                        );
                        let request_body = axum::body::to_bytes(request.into_body(), 65536)
                            .await
                            .unwrap();
                        let (transfer, expected_want) = if downloading_push {
                            let pushed = pushed.lock().unwrap();
                            let (oid, pack) = pushed.as_ref().unwrap();
                            let mut transfer = pkt_line("NAK\n").into_bytes();
                            transfer.extend(format!("{:04x}", pack.len() + 5).into_bytes());
                            transfer.push(1);
                            transfer.extend(pack);
                            transfer.extend(b"0000");
                            (transfer, format!("want {oid}"))
                        } else {
                            (transfer, expected_want)
                        };
                        assert!(String::from_utf8_lossy(&request_body).contains(&expected_want));
                        assert!(String::from_utf8_lossy(&request_body).contains("side-band-64k"));
                        if cancelling
                            || (recovering
                                && recovery_downloads.fetch_add(1, Ordering::SeqCst) == 0)
                        {
                            let (started, disposed) = if cancelling {
                                (cancelled_started, cancelled_disposed)
                            } else {
                                (recovery_started, recovery_disposed)
                            };
                            let prefix = transfer[..transfer.len() / 2].to_vec();
                            let stream = futures::stream::unfold(
                                (Some(prefix), started, disposed.drop_guard()),
                                |(prefix, started, guard)| async move {
                                    if let Some(prefix) = prefix {
                                        started.notify_one();
                                        Some((
                                            Ok::<_, std::io::Error>(prefix),
                                            (None, started, guard),
                                        ))
                                    } else {
                                        std::future::pending().await
                                    }
                                },
                            );
                            return Response::builder()
                                .header("content-type", "application/x-git-upload-pack-result")
                                .body(Body::from_stream(stream))
                                .unwrap();
                        }
                        Response::builder()
                            .header("content-type", "application/x-git-upload-pack-result")
                            .body(Body::from(transfer))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/{repository}/git-receive-pack",
                post(move |request: Request| {
                    let pushed = pushed_for_upload.clone();
                    let interrupted_push_requests = interrupted_push_requests_for_server.clone();
                    async move {
                        let interrupt_response =
                            request.uri().path().starts_with("/interrupted.git/");
                        assert_eq!(
                            request.headers()["content-type"],
                            "application/x-git-receive-pack-request"
                        );
                        let bytes = axum::body::to_bytes(request.into_body(), 65536)
                            .await
                            .unwrap();
                        let line_len =
                            usize::from_str_radix(std::str::from_utf8(&bytes[..4]).unwrap(), 16)
                                .unwrap();
                        let command = std::str::from_utf8(&bytes[4..line_len]).unwrap();
                        let fields = command.split_whitespace().collect::<Vec<_>>();
                        assert_eq!(fields[0], "0".repeat(40));
                        let oid = fields[1].to_string();
                        assert_eq!(fields[2].split('\0').next(), Some("refs/heads/fresh"));
                        assert!(!command.contains("atomic"));
                        let capabilities = command.split('\0').nth(1).unwrap();
                        assert!(capabilities.split_whitespace().any(|cap| cap == "report-status"));
                        assert!(capabilities.split_whitespace().any(|cap| cap == "side-band-64k"));
                        assert_eq!(&bytes[line_len..line_len + 4], b"0000");
                        let pack = bytes[line_len + 4..].to_vec();
                        assert_eq!(&pack[..4], b"PACK");
                        *pushed.lock().unwrap() = Some((oid, pack));
                        if interrupt_response {
                            interrupted_push_requests.fetch_add(1, Ordering::SeqCst);
                            let stream = futures::stream::unfold(false, |sent| async move {
                                if sent {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                    Some((
                                        Err(std::io::Error::new(
                                            std::io::ErrorKind::ConnectionReset,
                                            "response interrupted after accepting push",
                                        )),
                                        true,
                                    ))
                                } else {
                                    Some((
                                        Ok(Bytes::from(pkt_line(&format!(
                                            "\x01{}",
                                            pkt_line("unpack ok\n")
                                        )))),
                                        true,
                                    ))
                                }
                            });
                            return Response::builder()
                                .header("content-type", "application/x-git-receive-pack-result")
                                .body(Body::from_stream(stream))
                                .unwrap();
                        }
                        Response::builder()
                            .header("content-type", "application/x-git-receive-pack-result")
                            .body(Body::from(format!(
                                "{}0000",
                                pkt_line(&format!(
                                    "\x01{}{}0000",
                                    pkt_line("unpack ok\n"),
                                    pkt_line("ok refs/heads/fresh\n")
                                ))
                            )))
                            .unwrap()
                    }
                }),
            );
        axum::serve(listener, route).await.unwrap();
    });

    let transferred: Transferred = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "transfer",
            data_value!(
                format!("http://localhost:{port}/authenticated.git"),
                "transport-test-token"
            ),
        )
        .await?
        .into_typed()?;
    assert_eq!(transferred.oid, oid);
    assert_eq!(transferred.contents, "actual smart-HTTP pack transfer\n");

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    for function_name in ["http::client::send", "http::types::response::consume-body"] {
        let starts = oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name == function_name)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            starts.len(),
            2,
            "expected discovery and transfer {function_name} calls"
        );
        for start in starts {
            assert!(oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == start.oplog_index)
            }));
        }
    }
    assert!(oplog.iter().all(|entry| {
        !matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name.starts_with("sockets::"))
    }));

    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-tool-pack-transfer",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let clone_fields = |url: String, directory: &str| {
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace"])),
            ("repository", SchemaValue::String(url)),
            ("directory", optional_string(Some(directory))),
            ("origin", optional_string(None)),
            ("branch", optional_string(None)),
            ("depth", SchemaValue::Option { inner: None }),
            ("single-branch", SchemaValue::Bool(false)),
            ("no-single-branch", SchemaValue::Bool(false)),
            ("no-checkout", SchemaValue::Bool(false)),
            ("tags", SchemaValue::Bool(false)),
            ("no-tags", SchemaValue::Bool(false)),
        ])
    };
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "clone",
        clone_fields(format!("http://localhost:{port}/repo.git"), "clone"),
    )
    .await?;
    for (file, expected) in [
        ("file.txt", "actual smart-HTTP pack transfer\n".to_string()),
        (".git/refs/heads/main", format!("{oid}\n")),
        (".git/refs/remotes/origin/main", format!("{oid}\n")),
        (
            ".git/refs/remotes/origin/HEAD",
            "ref: refs/remotes/origin/main\n".to_string(),
        ),
    ] {
        assert_eq!(
            harness
                .executor
                .get_file_contents(&harness.worker_id, &format!("/workspace/clone/{file}"))
                .await?
                .as_ref(),
            expected.as_bytes(),
            "cloned {file}"
        );
    }
    let recovery_url = format!("http://localhost:{port}/recover.git");
    {
        let recovery = invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "clone",
            clone_fields(recovery_url, "recovered"),
        );
        tokio::pin!(recovery);
        tokio::select! {
            result = &mut recovery => anyhow::bail!("clone settled before the partial download gate: {result:?}"),
            started = tokio::time::timeout(Duration::from_secs(30), recovery_started.notified()) => { started?; }
        }
        harness.executor.simulated_crash(&harness.worker_id).await?;
        let evidence = tokio::time::timeout(Duration::from_secs(30), &mut recovery)
            .await
            .context("clone did not recover from a partial download")??;
        assert!(evidence.is_some());
    }
    tokio::time::timeout(Duration::from_secs(5), recovery_disposed.cancelled()).await?;
    assert_eq!(recovery_downloads.load(Ordering::SeqCst), 2);
    for (file, expected) in [
        ("file.txt", "actual smart-HTTP pack transfer\n".to_string()),
        (".git/refs/heads/main", format!("{oid}\n")),
        (".git/refs/remotes/origin/main", format!("{oid}\n")),
    ] {
        assert_eq!(
            harness
                .executor
                .get_file_contents(&harness.worker_id, &format!("/workspace/recovered/{file}"))
                .await?
                .as_ref(),
            expected.as_bytes(),
            "recovered {file}"
        );
    }

    let caller_agent = agent_key!("ToolStreamingCaller", "git-tool-pack-transfer");
    let gate = harness
        .executor
        .invoke_and_await_agent(
            &harness.caller_component,
            &caller_agent,
            "native_veto_gate",
            data_value!(),
        )
        .await?
        .into_return_value()
        .expect("cancellation promise");
    let gate_promise_id = PromiseId::from_value(&gate)?;
    {
        let cancellation = harness.executor.invoke_and_await_agent(
            &harness.caller_component,
            &caller_agent,
            "cancel_git_clone",
            crate::raw_params(vec![
                SchemaValue::String("/workspace".to_string()),
                SchemaValue::String(format!("http://localhost:{port}/cancelled.git")),
                SchemaValue::String("cancelled".to_string()),
                gate,
            ]),
        );
        tokio::pin!(cancellation);
        tokio::select! {
            result = &mut cancellation => anyhow::bail!("clone cancellation settled before the download gate: {result:?}"),
            started = tokio::time::timeout(Duration::from_secs(30), cancelled_started.notified()) => { started?; }
        }
        harness
            .executor
            .complete_promise(
                &harness.executor.context.default_environment_id,
                &gate_promise_id,
                vec![],
            )
            .await?;
        let cancelled: bool = tokio::time::timeout(Duration::from_secs(30), &mut cancellation)
            .await
            .context("active clone cancellation did not settle")??
            .into_typed()?;
        assert!(
            cancelled,
            "active tool cancellation must select the typed RPC Cancelled result"
        );
    }
    tokio::time::timeout(Duration::from_secs(5), cancelled_disposed.cancelled()).await?;
    for path in ["refs/heads/main", "refs/remotes/origin/main"] {
        assert!(
            harness
                .executor
                .get_file_contents(
                    &harness.worker_id,
                    &format!("/workspace/cancelled/.git/{path}")
                )
                .await
                .is_err(),
            "a cancelled partial pack must not publish {path}"
        );
    }
    let usable = invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "status",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/recovered"])),
            ("paths", string_list(&[])),
            ("short", SchemaValue::Bool(true)),
            ("porcelain", SchemaValue::String("v1".to_string())),
            ("null", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record { fields }) = usable else {
        anyhow::bail!("expected status result after cancellation");
    };
    assert!(matches!(&fields[0], SchemaValue::List { elements } if elements.is_empty()));
    invoke_filesystem_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/file.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("pushed over wasi-http\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "add",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/repo"])),
            ("paths", string_list(&["file.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let pushed_oid = git_commit_oid(
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "commit",
            BTreeMap::from([
                ("cwd", SchemaValue::String("/".to_string())),
                ("working-directory", string_list(&["/workspace/repo"])),
                ("message", string_list(&["push fixture"])),
                ("author", optional_string(None)),
                ("allow-empty", SchemaValue::Bool(false)),
            ]),
        )
        .await?,
    )?;
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "push",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/repo"])),
            (
                "remote",
                optional_string(Some(&format!("http://localhost:{port}/repo.git"))),
            ),
            ("refspecs", string_list(&["main:refs/heads/fresh"])),
            ("set-upstream", SchemaValue::Bool(false)),
            ("delete", SchemaValue::Bool(false)),
            ("tags", SchemaValue::Bool(false)),
            ("all", SchemaValue::Bool(false)),
            ("force", SchemaValue::Bool(false)),
            ("force-with-lease", SchemaValue::Bool(false)),
            ("lease", optional_string(None)),
            ("atomic", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    assert_eq!(pushed.lock().unwrap().as_ref().unwrap().0, pushed_oid);
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "clone",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace"])),
            (
                "repository",
                SchemaValue::String(format!("http://localhost:{port}/pushed.git")),
            ),
            ("directory", optional_string(Some("roundtrip"))),
            ("origin", optional_string(None)),
            ("branch", optional_string(None)),
            ("depth", SchemaValue::Option { inner: None }),
            ("single-branch", SchemaValue::Bool(false)),
            ("no-single-branch", SchemaValue::Bool(false)),
            ("no-checkout", SchemaValue::Bool(false)),
            ("tags", SchemaValue::Bool(false)),
            ("no-tags", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    for (file, expected) in [
        ("file.txt", "pushed over wasi-http\n".to_string()),
        (".git/refs/heads/fresh", format!("{pushed_oid}\n")),
    ] {
        assert_eq!(
            harness
                .executor
                .get_file_contents(&harness.worker_id, &format!("/workspace/roundtrip/{file}"))
                .await?
                .as_ref(),
            expected.as_bytes()
        );
    }
    let interrupted_fields = BTreeMap::from([
        ("cwd", SchemaValue::String("/".to_string())),
        ("working-directory", string_list(&["/workspace/repo"])),
        (
            "remote",
            optional_string(Some(&format!("http://localhost:{port}/interrupted.git"))),
        ),
        ("refspecs", string_list(&["main:refs/heads/fresh"])),
        ("set-upstream", SchemaValue::Bool(false)),
        ("delete", SchemaValue::Bool(false)),
        ("tags", SchemaValue::Bool(false)),
        ("all", SchemaValue::Bool(false)),
        ("force", SchemaValue::Bool(false)),
        ("force-with-lease", SchemaValue::Bool(false)),
        ("lease", optional_string(None)),
        ("atomic", SchemaValue::Bool(false)),
        ("authentication", SchemaValue::Option { inner: None }),
    ]);
    let push_path = vec!["push".to_string()];
    let push_model = harness.git_definition.canonical_input_model(
        harness
            .git_definition
            .command_index_by_path(&push_path)
            .unwrap(),
    )?;
    let push_input = TypedSchemaValue::new(
        push_model.record_schema,
        SchemaValue::Record {
            fields: push_model
                .fields
                .iter()
                .map(|field| interrupted_fields[field.name.as_str()].clone())
                .collect(),
        },
    );
    let interrupted_key = IdempotencyKey::fresh();
    let interrupted = tokio::time::timeout(
        Duration::from_secs(30),
        harness.executor.invoke_external_tool(
            &harness.worker_id.agent_id,
            harness.fingerprint,
            interrupted_key.clone(),
            ToolName::try_from("git").unwrap(),
            push_path.clone(),
            push_input.clone(),
            InvocationContextStack::fresh(),
            harness.caller.clone(),
            None,
        ),
    )
    .await
    .context("interrupted push did not settle")??;
    let AgentInvocationResult::ExternalTool {
        result: Err(SerializableToolRpcError::RemoteToolError(error)),
    } = &interrupted.result
    else {
        anyhow::bail!(
            "expected a remote tool error for the lost push response, got {interrupted:?}"
        );
    };
    assert!(
        matches!(error.as_ref(), SerializableToolError::CustomError(error) if error.name == "git-error")
    );
    assert_eq!(pushed.lock().unwrap().as_ref().unwrap().0, pushed_oid);
    assert_eq!(
        interrupted_push_requests.load(Ordering::SeqCst),
        1,
        "an accepted receive-pack POST must not be blindly retried"
    );
    let status_fields = BTreeMap::from([
        ("cwd", SchemaValue::String("/".to_string())),
        ("working-directory", string_list(&["/workspace/repo"])),
        ("paths", string_list(&[])),
        ("short", SchemaValue::Bool(true)),
        ("porcelain", SchemaValue::String("v1".to_string())),
        ("null", SchemaValue::Bool(false)),
    ]);
    let status = tokio::time::timeout(
        Duration::from_secs(30),
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "status",
            status_fields.clone(),
        ),
    )
    .await
    .context("status after interrupted push did not settle")??;
    let Some(SchemaValue::Record { fields }) = status else {
        anyhow::bail!("expected status result");
    };
    assert!(matches!(&fields[0], SchemaValue::List { elements } if elements.is_empty()));
    harness.executor.simulated_crash(&harness.worker_id).await?;
    let replayed = tokio::time::timeout(
        Duration::from_secs(30),
        harness.executor.invoke_external_tool(
            &harness.worker_id.agent_id,
            harness.fingerprint,
            interrupted_key,
            ToolName::try_from("git").unwrap(),
            push_path,
            push_input,
            InvocationContextStack::fresh(),
            harness.caller.clone(),
            None,
        ),
    )
    .await
    .context("failed push lookup after restart did not settle")??;
    assert_eq!(replayed.result, interrupted.result);
    let status = tokio::time::timeout(
        Duration::from_secs(30),
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "status",
            status_fields,
        ),
    )
    .await
    .context("status after restart did not settle")??;
    let Some(SchemaValue::Record { fields }) = status else {
        anyhow::bail!("expected status after restart");
    };
    assert!(matches!(&fields[0], SchemaValue::List { elements } if elements.is_empty()));
    assert_eq!(interrupted_push_requests.load(Ordering::SeqCst), 1);
    let tool_oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(tool_oplog.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name == "http::client::send")
    }));
    assert!(tool_oplog.iter().all(|entry| {
        !matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name.starts_with("sockets::"))
    }));
    server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_remote_secrets_redirects_and_discovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent_secret::{
        AgentSecretId, AgentSecretRevision, CanonicalAgentSecretPath,
    };
    use golem_common::schema::SecretValuePayload;
    use golem_service_base::model::agent_secret::AgentSecret;

    fn stalled_body(
        bytes: Vec<u8>,
        disposed: &Arc<std::sync::Mutex<Vec<tokio_util::sync::CancellationToken>>>,
    ) -> Body {
        let token = tokio_util::sync::CancellationToken::new();
        disposed.lock().unwrap().push(token.clone());
        let stream = futures::stream::unfold(
            (Some(bytes), token.drop_guard()),
            |(bytes, guard)| async move {
                if let Some(bytes) = bytes {
                    Some((Ok::<_, std::io::Error>(bytes), (None, guard)))
                } else {
                    std::future::pending().await
                }
            },
        );
        Body::from_stream(stream)
    }

    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-remote-auth",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let base = format!("http://localhost:{port}");
    let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, bool)>::new()));
    let seen = requests.clone();
    let disposed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let body_disposal = disposed.clone();
    let oid = "1234567890123456789012345678901234567890";
    let tag = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let pkt = |payload: &str| format!("{:04x}{payload}", payload.len() + 4);
    let advertisement = format!(
        "{}0000{}{}{}{}0000",
        pkt("# service=git-upload-pack\n"),
        pkt(&format!("{oid} HEAD\0symref=HEAD:refs/heads/main\n")),
        pkt(&format!("{oid} refs/heads/main\n")),
        pkt(&format!("{tag} refs/tags/v1\n")),
        pkt(&format!("{oid} refs/tags/v1^{{}}\n"))
    );
    let router = Router::new().route(
        "/{repository}/info/refs",
        get(move |Path(repository): Path<String>, request: Request| {
            let seen = seen.clone();
            let advertisement = advertisement.clone();
            let disposed = body_disposal.clone();
            async move {
                let authorized = request.headers().get("authorization").is_some();
                seen.lock().unwrap().push((repository.clone(), authorized));
                let (status, location) = match repository.as_str() {
                    "same" => (
                        302,
                        Some(format!(
                            "http://localhost:{port}/repo/info/refs?service=git-upload-pack"
                        )),
                    ),
                    "cross" => (
                        302,
                        Some(format!(
                            "http://127.0.0.1:{port}/public/info/refs?service=git-upload-pack"
                        )),
                    ),
                    "denied" => (401, None),
                    "repo"
                        if request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            != Some("Bearer transport-secret") =>
                    {
                        (401, None)
                    }
                    _ => (200, None),
                };
                let mut response = Response::builder().status(status).header(
                    "content-type",
                    "application/x-git-upload-pack-advertisement",
                );
                if let Some(location) = location {
                    response = response.header("location", location);
                }
                let body = if repository == "invalid" {
                    stalled_body(b"0011not a service".to_vec(), &disposed)
                } else if repository == "partial" {
                    let prefix = advertisement.split("refs/heads/main\n").next().unwrap();
                    let prefix = format!("{prefix}refs/heads/main\n");
                    let stream = futures::stream::iter([
                        Ok(prefix.into_bytes()),
                        Err(std::io::Error::other("injected body failure")),
                    ]);
                    Body::from_stream(stream)
                } else if status == 200 {
                    Body::from(advertisement)
                } else {
                    stalled_body(b"unused body remains open".to_vec(), &disposed)
                };
                response.body(body).unwrap()
            }
        }),
    );
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    }));

    let command_index = harness
        .git_definition
        .command_index_by_path(&["ls-remote".to_string()])
        .unwrap();
    let model = harness
        .git_definition
        .canonical_input_model(command_index)?;
    let SchemaType::Option { inner, .. } = &model
        .fields
        .iter()
        .find(|field| field.name == "authentication")
        .unwrap()
        .type_
    else {
        anyhow::bail!("expected optional authentication")
    };
    let SchemaType::Secret { spec, .. } = inner.as_ref() else {
        anyhow::bail!("expected opaque authentication secret")
    };
    let secret_type = SchemaGraph {
        defs: model.record_schema.defs.clone(),
        root: *spec.inner.clone(),
    };
    let secret_id = AgentSecretId::new();
    let secret_path = vec!["git-auth".to_string()];
    let secret_value = golem_common::schema::render::from_json_value(
        &secret_type,
        &secret_type.root,
        &serde_json::json!({"origin": base, "bearer": "transport-secret"}),
    )?;
    harness.environment_state.set_agent_secret(AgentSecret {
        id: secret_id,
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: harness.context.default_environment_id,
        path: CanonicalAgentSecretPath(secret_path.clone()),
        revision: AgentSecretRevision::INITIAL,
        secret_type,
        secret_value: Some(secret_value),
    });
    let secret = SchemaValue::Option {
        inner: Some(Box::new(SchemaValue::Secret(SecretValuePayload {
            secret_id: secret_id.0,
            config_key: Some(secret_path),
            version: 0,
            resolved_at: jiff::Timestamp::now(),
            category: None,
        }))),
    };
    let invoke = |repository: &str, heads: bool, tags: bool, symref: bool| {
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "ls-remote",
            BTreeMap::from([
                ("cwd", SchemaValue::String("/".to_string())),
                ("working-directory", string_list(&["/workspace/repo"])),
                ("authentication", secret.clone()),
                (
                    "repository",
                    optional_string(Some(&format!("{base}/{repository}"))),
                ),
                ("heads", SchemaValue::Bool(heads)),
                ("tags", SchemaValue::Bool(tags)),
                ("symref", SchemaValue::Bool(symref)),
            ]),
        )
    };
    for (repository, heads, tags, expected) in [
        (
            "same",
            false,
            false,
            format!(
                "ref: refs/heads/main\tHEAD\n{oid}\tHEAD\n{oid}\trefs/heads/main\n{tag}\trefs/tags/v1\n{oid}\trefs/tags/v1^{{}}\n"
            ),
        ),
        ("cross", true, false, format!("{oid}\trefs/heads/main\n")),
        (
            "repo",
            false,
            true,
            format!("{tag}\trefs/tags/v1\n{oid}\trefs/tags/v1^{{}}\n"),
        ),
    ] {
        let Some(SchemaValue::Record { fields }) = invoke(repository, heads, tags, true).await?
        else {
            anyhow::bail!("expected discovery result")
        };
        assert_eq!(fields[1], SchemaValue::String(expected));
    }
    assert!(
        requests
            .lock()
            .unwrap()
            .contains(&("repo".to_string(), true))
    );
    assert!(
        requests
            .lock()
            .unwrap()
            .contains(&("public".to_string(), false))
    );
    let denied = invoke("denied", false, false, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(denied.contains("noninteractive credentials"));
    assert!(!denied.contains("transport-secret"));
    for repository in ["invalid", "partial"] {
        assert!(invoke(repository, false, false, false).await.is_err());
    }
    let Some(SchemaValue::Record { fields }) = invoke("repo", true, false, false).await? else {
        anyhow::bail!("expected successful discovery after failed response bodies")
    };
    assert_eq!(
        fields[1],
        SchemaValue::String(format!("{oid}\trefs/heads/main\n"))
    );
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "config",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/repo"])),
            ("local", SchemaValue::Bool(true)),
            (
                "key",
                SchemaValue::String("http.followRedirects".to_string()),
            ),
            ("value", optional_string(Some("false"))),
        ]),
    )
    .await?;
    let before = requests.lock().unwrap().len();
    assert!(
        invoke("same", false, false, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("http.followRedirects")
    );
    assert_eq!(requests.lock().unwrap().len(), before + 1);
    let bodies = disposed.lock().unwrap().clone();
    assert!(bodies.len() >= 4);
    for body in bodies {
        tokio::time::timeout(Duration::from_secs(5), body.cancelled()).await?;
    }
    let oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().all(|entry| !matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name.starts_with("sockets::"))));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn filesystem_tools_work_through_guest_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;

    exercise_guest_invoked_filesystem_tools(
        &executor,
        deps,
        &context,
        &environment_state,
        &caller_component,
        filesystem_tools,
    )
    .await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn clock_races_complete_through_tool_entity_without_suspending_owner(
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

    let agent = agent_key!("ToolStreamingCaller", "clock-race-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let boundary = executor.oplog_max_index(&worker).await?;
    let result = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "clock_races_through_tool_entity",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, ["2", "2", "timer", "flag", "settled"]);

    let interval = executor.get_oplog(&worker, boundary).await?;
    assert!(
        interval
            .iter()
            .filter(|entry| entry.oplog_index > boundary)
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "tool/entity clock-race interval unexpectedly contained a Suspend entry"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn tool_bodies_read_pending_card_events_without_scanning_the_invocation_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const LOCAL_READS: u32 = 500;
    const TOOL_CALLS: u32 = 15;

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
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

    let agent = agent_key!("ToolStreamingCaller", "card-boundary-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let boundary = executor.oplog_max_index(&worker).await?;
    let entries_read_before = executor.oplog_entries_read(&worker.agent_id);
    let completed = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "local_clocks_then_tool_clocks",
            data_value!(LOCAL_READS, TOOL_CALLS),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(completed, TOOL_CALLS);
    let entries_read = executor.oplog_entries_read(&worker.agent_id) - entries_read_before;

    let interval = executor.get_oplog(&worker, boundary).await?;
    let tool_bodies = interval
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke"
            )
        })
        .count();
    assert_eq!(tool_bodies, TOOL_CALLS as usize);
    let invocation_entries = interval
        .iter()
        .filter(|entry| entry.oplog_index > boundary)
        .count() as u64;
    // Each tool body crosses the card event boundary in a new entity Store. Reading the
    // pending card events must not depend on how many entries the invocation appended before.
    assert!(
        entries_read < invocation_entries,
        "tool bodies read {entries_read} oplog entries during an invocation of \
         {invocation_entries} entries"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn long_clock_through_tool_entity_suspends_and_reconstructs_owner(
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
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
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

    let agent = agent_key!("ToolStreamingCaller", "long-clock-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let loads = executor.instance_load_count(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "long_clock_through_tool_entity",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("tool timer finished before suspension: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(15), async {
            executor.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10)).await?;
            while executor.worker_is_loaded(&worker.clone()).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let result = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, ["20", "settled"]);
    assert!(executor.instance_load_count(&worker.agent_id) > loads);
    let follow_up = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "clock_races_through_tool_entity",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(follow_up, ["2", "2", "timer", "flag", "settled"]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn aggregate_clocks_through_tool_entities_suspend_after_short_result(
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
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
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
    let agent = agent_key!("ToolStreamingCaller", "aggregate-clock-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let loads = executor.instance_load_count(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "aggregate_clocks_through_tool_entities",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("aggregate finished before suspension: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(15), async {
            executor.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10)).await?;
            while executor.worker_is_loaded(&worker.clone()).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let parked = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let entity_starts: Vec<_> = parked
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(entity_starts.len(), 2);
    assert_eq!(
        parked
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::End(params) if entity_starts.contains(&params.start_index)
            ))
            .count(),
        1,
        "the short producer must finish before the remaining aggregate wait unloads"
    );
    let result = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, ["20", "2", "settled"]);
    assert!(executor.instance_load_count(&worker.agent_id) > loads);
    let follow_up = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "clock_races_through_tool_entity",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(follow_up, ["2", "2", "timer", "flag", "settled"]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_web_fetch_has_expected_behavior_and_replays_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("web_fetch")] web_fetch: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, web_fetch)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", web_fetch.wasm_name)),
        false,
        true,
    )
    .await?;
    let definition = metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("web-fetch"))
        .cloned()
        .expect("web-fetch metadata is present");
    assert!(!definition.requires_filesystem);
    for command in &definition.commands.nodes {
        if let Some(body) = &command.body {
            assert!(
                body.annotations
                    .as_ref()
                    .expect("web-fetch command body has annotations")
                    .open_world
            );
        }
    }
    let command_index = definition
        .command_index_by_path(&[])
        .expect("web-fetch root command is present");
    let command_body = definition.commands.nodes[command_index]
        .body
        .as_ref()
        .expect("web-fetch root command has a body");
    let conversion_option = command_body
        .options
        .iter()
        .find(|option| option.long == "convert-html-to-text")
        .expect("web-fetch exports the convert-html-to-text option");
    assert!(!conversion_option.required);
    assert!(matches!(
        conversion_option.shape,
        OptionShape::Scalar(SchemaType::Bool { .. })
    ));
    let input_schema = definition.canonical_input_record_schema(command_index)?;
    let SchemaType::Record { fields, .. } = &input_schema.root else {
        anyhow::bail!("web-fetch canonical input is not a record")
    };
    let conversion_field = fields
        .iter()
        .find(|field| field.name == "convert-html-to-text")
        .expect("web-fetch canonical input contains convert-html-to-text");
    assert_eq!(
        conversion_field.body,
        SchemaType::option(SchemaType::bool())
    );
    let deployment = ToolDeployment::new(context.account_id, &provider_component)
        .tools(metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "web-fetch");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    let WebFetchHttpServers {
        source_port,
        target_port,
        source_server,
        source_requests,
        target_requests,
        target_server,
        bounded_body_gate,
        timeout_started,
        timeout_cancelled,
        interrupted_started,
        interrupted_requests,
    } = start_web_fetch_http_servers().await;
    let source_url = |path: &str| format!("http://127.0.0.1:{source_port}{path}");

    let html = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/html"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(html.0, source_url("/html"));
    assert_eq!(html.1, 200);
    assert_eq!(html.2.as_deref(), Some("text/html; charset=utf-8"));
    assert_eq!(
        html.3,
        "<html><body><h1>Fetch title</h1><script>hidden()</script><p>Readable body.</p></body></html>"
    );
    assert!(!html.4);

    let converted_html = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/html"), None, None, None, Some(true)),
        )
        .await?,
    )?;
    assert!(
        converted_html.3.contains("Fetch title"),
        "{}",
        converted_html.3
    );
    assert!(
        converted_html.3.contains("Readable body."),
        "{}",
        converted_html.3
    );
    assert!(!converted_html.3.contains("hidden"), "{}", converted_html.3);
    assert!(!converted_html.3.contains("<h1>"), "{}", converted_html.3);
    assert!(!converted_html.3.contains("<p>"), "{}", converted_html.3);
    assert!(!converted_html.4);

    let missing = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/missing"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(missing.1, 404);
    assert_eq!(missing.3, "missing body");

    let relative = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/relative"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(relative.0, source_url("/relative-final"));
    assert_eq!(relative.3, "relative target");

    let cross_host = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/cross-host"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(
        cross_host.0,
        format!("http://127.0.0.1:{target_port}/cross-host-final")
    );
    assert_eq!(cross_host.3, "cross-host target");
    assert_eq!(target_requests.load(Ordering::SeqCst), 1);

    let streaming = expect_web_fetch_success(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            invoke_web_fetch(
                &executor,
                &worker_id.agent_id,
                fingerprint,
                caller.clone(),
                &definition,
                IdempotencyKey::fresh(),
                web_fetch_input(source_url("/streaming"), None, Some(5), None, None),
            ),
        )
        .await
        .expect("bounded fetch must return before the server finishes the body")?,
    )?;
    bounded_body_gate.notify_waiters();
    assert_eq!(streaming.3, "abcde");
    assert!(streaming.4);

    for (path, expected) in [
        ("/invalid-utf8", "invalid-text-encoding"),
        ("/binary", "unsupported-content-type"),
        ("/cycle", "unsafe-redirect"),
    ] {
        let result = invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url(path), None, None, None, None),
        )
        .await?;
        assert_tool_error(result, expected, "web-fetch")?;
    }

    let no_redirects = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        IdempotencyKey::fresh(),
        web_fetch_input(source_url("/relative"), None, None, Some(0), None),
    )
    .await?;
    assert_tool_error(no_redirects, "redirect-limit", "web-fetch")?;

    let invalid_limit = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        IdempotencyKey::fresh(),
        web_fetch_input(
            source_url("/html"),
            None,
            Some(5 * 1024 * 1024 + 1),
            None,
            None,
        ),
    )
    .await?;
    assert_tool_error(invalid_limit, "invalid-safety-limit", "web-fetch")?;

    let timed_out = {
        let timed_out = invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/slow-stream"), Some(500), None, None, None),
        );
        let (started, result) = tokio::join!(
            tokio::time::timeout(std::time::Duration::from_secs(2), timeout_started),
            tokio::time::timeout(std::time::Duration::from_secs(2), timed_out),
        );
        started
            .expect("slow response body did not start")
            .map_err(|_| anyhow::anyhow!("slow response producer stopped before starting"))?;
        result.expect("web-fetch total deadline did not stop an active response stream")?
    };
    assert_tool_error(timed_out, "timeout", "web-fetch")?;
    tokio::time::timeout(std::time::Duration::from_secs(2), timeout_cancelled)
        .await
        .expect("timed-out web-fetch did not cancel the response body")
        .map_err(|_| anyhow::anyhow!("slow response producer stopped without cancellation"))?;

    let header_timeout = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        IdempotencyKey::fresh(),
        web_fetch_input(source_url("/slow-headers"), Some(300), None, None, None),
    )
    .await?;
    assert_tool_error(header_timeout, "timeout", "web-fetch")?;

    let replay_key = IdempotencyKey::fresh();
    let replay_input = web_fetch_input(source_url("/cross-host"), None, None, None, None);
    let first = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            replay_key.clone(),
            replay_input.clone(),
        )
        .await?,
    )?;
    let target_requests_before_restart = target_requests.load(Ordering::SeqCst);
    assert_eq!(target_requests_before_restart, 2);

    let interrupted_key = IdempotencyKey::fresh();
    let interrupted_input =
        web_fetch_input(source_url("/interrupted"), Some(10_000), None, None, None);
    let interrupted = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        interrupted_key.clone(),
        interrupted_input.clone(),
    );
    tokio::pin!(interrupted);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::select! {
            started = interrupted_started => started
                .map_err(|_| anyhow::anyhow!("interrupted response producer stopped before starting")),
            result = &mut interrupted => anyhow::bail!(
                "web-fetch completed before the worker interruption: {result:?}"
            ),
        }
    })
    .await
    .expect("interrupted response body did not start")?;
    assert_eq!(interrupted_requests.load(Ordering::SeqCst), 1);
    let source_requests_before_restart = source_requests.load(Ordering::SeqCst);

    executor.simulated_crash(&worker_id).await?;
    let interrupted_result = expect_web_fetch_success(
        tokio::time::timeout(std::time::Duration::from_secs(10), &mut interrupted)
            .await
            .expect("interrupted web-fetch did not recover after the simulated crash")?,
    )?;
    assert_eq!(interrupted_result.3, "retried after interruption");
    assert_eq!(
        interrupted_requests.load(Ordering::SeqCst),
        2,
        "an interrupted incomplete fetch must retry its GET during recovery"
    );
    assert_eq!(
        source_requests.load(Ordering::SeqCst),
        source_requests_before_restart + 1,
        "component reconstruction must replay completed source requests without repeating HTTP"
    );
    assert_eq!(
        target_requests.load(Ordering::SeqCst),
        target_requests_before_restart,
        "component reconstruction must replay completed redirected requests without repeating HTTP"
    );
    let replayed_interrupted = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            interrupted_key,
            interrupted_input,
        )
        .await?,
    )?;
    assert_eq!(replayed_interrupted, interrupted_result);

    let replayed = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller,
            &definition,
            replay_key,
            replay_input,
        )
        .await?,
    )?;
    assert_eq!(replayed, first);
    assert_eq!(
        target_requests.load(Ordering::SeqCst),
        target_requests_before_restart,
        "completed fetch must replay after worker restart without repeating HTTP"
    );
    assert_eq!(
        interrupted_requests.load(Ordering::SeqCst),
        2,
        "retrying a recovered incomplete fetch must not repeat its GET"
    );
    assert_eq!(
        source_requests.load(Ordering::SeqCst),
        source_requests_before_restart + 1,
        "retrying recovered and completed fetches must not repeat HTTP"
    );

    executor.shutdown_and_wait_for_invocation_loops().await?;
    source_server.abort();
    target_server.abort();
    Ok(())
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
