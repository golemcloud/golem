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

use axum::Router;
use axum::extract::{Path, State};
use axum::routing::post;
use futures::StreamExt;
use golem_common::agent_key;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::ExtractedComponentMetadata;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::application::ApplicationId;
use golem_common::model::card::owner::{EmptyOwnerPattern, PolymorphicEmptyOwnerPattern};
use golem_common::model::card::{
    NetworkResourcePattern, PolymorphicClassPermissionPattern, PolymorphicPermissionPattern,
    ResourcePattern, ToolPermissionMonomorphizationContext, default_tool_initial_permission_grants,
};
use golem_common::model::component::ComponentId;
use golem_common::model::component::{
    AgentTypeInitialPermissions, ComponentDto, ComponentName, ComponentRevision,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::payload::types::{
    PublicToolOperationTerminal, SerializableToolError, SerializableToolRpcError,
};
use golem_common::model::oplog::{
    HostResponseP3HttpClientRequestBodyTransmission, OplogEntry, OplogIndex, PublicAgentEntityKind,
    PublicOplogEntry, PublicOplogEntryAttribution, PublicOplogEntryWithIndex,
};
use golem_common::model::tool::{
    HostToolId, RegisteredTool, SecretKeyScope, ToolBindingOwner, ToolDeploymentState,
    ToolFilesystemAccess, ToolName, ToolProvisionConfig, ToolSource,
};
use golem_common::model::tool_middleware::{
    CompiledToolMiddlewareOccurrence, RegisteredToolMiddleware, ToolMiddlewareName,
    ToolMiddlewareSource,
};
use golem_common::schema::tool::Tool;
use golem_common::schema::tool::{ToolMiddleware, ToolMiddlewareScope};
use golem_common::schema::{FromSchema, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use golem_common::{
    data_value,
    model::{
        AgentFingerprint, AgentId, AgentInvocationOutput, AgentInvocationResult, IdempotencyKey,
        InvocationId, OwnedAgentId, RetryConfig,
    },
};
use golem_component_host::extraction::extract_component_metadata;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::component::Component as ComponentMetadata;
use golem_test_framework::dsl::{
    SETTLE_TIMEOUT, StoreComponentBuilder, TestDsl, spin_until, within,
};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor::services::environment_state::{
    EnvironmentStateService, ToolDiscoveryError,
};
use golem_worker_executor::services::golem_config::GolemConfig;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    CrashCheckpoint, CrashCheckpointServer, LastUniqueId, PrecompiledComponent, PromiseCheckpoint,
    PromiseCheckpointServer, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    ToolDeployment, WorkerExecutorTestDependencies, native_streaming_tool_metadata,
    start_with_overrides,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// Starts an executor with agent sockets enabled. The Rust tool streaming fixtures park at crash
/// checkpoints and count trap attempts over raw TCP connections to the test.
pub(super) async fn start_with_agent_sockets(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(deps, context, overrides.with_agent_sockets()).await
}

pub(super) static ATTACHMENT_PRESSURE_TEST_PERMIT: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(1);

/// One-line structural description of a public oplog entry for test diagnostics.
pub(super) fn describe_public_entry(entry: &PublicOplogEntry) -> String {
    match entry {
        PublicOplogEntry::Start(params) => format!(
            "Start {} parent={:?} owner={:?} type={:?}",
            params.function_name,
            params.parent_start_index,
            params.observational_owner,
            params.durable_function_type
        ),
        PublicOplogEntry::End(params) => format!(
            "End start={} response={}",
            params.start_index,
            if params.response.is_some() {
                "some"
            } else {
                "none"
            }
        ),
        PublicOplogEntry::Cancelled(params) => format!("Cancelled start={}", params.start_index),
        other => {
            let debug = format!("{other:?}");
            debug
                .split_once(['(', '{'])
                .map(|(name, _)| name.trim().to_string())
                .unwrap_or(debug)
        }
    }
}

/// Indices of the recorded `Start` entries before `boundary` whose terminal was recorded at or
/// after `boundary` (or not at all).
pub(super) fn incomplete_starts_before(
    recorded: &[PublicOplogEntryWithIndex],
    boundary: OplogIndex,
) -> Vec<OplogIndex> {
    let mut open = BTreeMap::new();
    for entry in recorded.iter().filter(|entry| entry.oplog_index < boundary) {
        match &entry.entry {
            PublicOplogEntry::Start(_) => {
                open.insert(entry.oplog_index, ());
            }
            PublicOplogEntry::End(params) => {
                open.remove(&params.start_index);
            }
            PublicOplogEntry::Cancelled(params) => {
                open.remove(&params.start_index);
            }
            _ => {}
        }
    }
    open.into_keys().collect()
}

#[derive(Debug, FromSchema)]
pub(super) struct StreamEvidence {
    pub(super) output: Vec<u8>,
    pub(super) chunks_read: u32,
    pub(super) bytes_read: u64,
    pub(super) output_closed: bool,
    pub(super) completion: String,
}

#[derive(Debug, FromSchema)]
pub(super) struct RedactionEvidence {
    pub(super) output: Vec<u8>,
    pub(super) stdout_terminal: String,
    pub(super) stderr: Vec<u8>,
    pub(super) stderr_terminal: String,
    pub(super) outcome: String,
}

#[derive(Debug, FromSchema)]
pub(super) struct CliToolEvidence {
    pub(super) exit_code: i32,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
}

impl CliToolEvidence {
    /// `exit {exit_code}; stdout: {stdout}; stderr: {stderr}`, with both streams decoded lossily.
    pub(super) fn describe(&self) -> String {
        format!(
            "exit {}; stdout: {}; stderr: {}",
            self.exit_code,
            String::from_utf8_lossy(&self.stdout),
            String::from_utf8_lossy(&self.stderr),
        )
    }
}

#[derive(Debug, FromSchema)]
pub(super) struct MoonBitDualOutputEvidence {
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) result: String,
}

#[derive(Debug, PartialEq, Eq, FromSchema)]
pub(super) struct SecretPolicyObservation {
    pub(super) label: String,
    pub(super) config_resolved: bool,
    pub(super) configured_secret_revealed: bool,
    pub(super) input_secret_revealed: bool,
}

#[derive(Debug, PartialEq, Eq, FromSchema)]
pub(super) struct SecretPolicyEvidence {
    pub(super) middleware: Vec<SecretPolicyObservation>,
    pub(super) leaf_revealed: bool,
}

/// A deployment of the Rust provider's tools. The Rust provider defines `capable-streaming`,
/// whose binding gets filesystem access.
pub(crate) fn rust_provider_deployment(
    account_id: AccountId,
    provider: &golem_common::model::component::ComponentDto,
    tools: Vec<golem_common::schema::tool::Tool>,
) -> ToolDeployment {
    ToolDeployment::new(account_id, provider)
        .tools(tools)
        .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
}

pub(super) fn filesystem_tool_input(
    fields: Vec<(&str, SchemaType, SchemaValue)>,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(
            fields
                .iter()
                .map(|(name, body, _)| golem_common::schema::NamedFieldType {
                    name: (*name).to_string(),
                    body: body.clone(),
                    metadata: Default::default(),
                })
                .collect(),
        )),
        SchemaValue::Record {
            fields: fields.into_iter().map(|(_, _, value)| value).collect(),
        },
    )
}

/// A `string` field of [`filesystem_tool_input`].
pub(super) fn string_input<'a>(name: &'a str, value: &str) -> (&'a str, SchemaType, SchemaValue) {
    (
        name,
        SchemaType::string(),
        SchemaValue::String(value.to_string()),
    )
}

/// A `bool` field of [`filesystem_tool_input`].
pub(super) fn bool_input(name: &str, value: bool) -> (&str, SchemaType, SchemaValue) {
    (name, SchemaType::bool(), SchemaValue::Bool(value))
}

/// An optional `u32` tool input field.
pub(super) fn optional_u32(value: Option<u32>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::u32()),
        SchemaValue::Option {
            inner: value.map(|value| Box::new(SchemaValue::U32(value))),
        },
    )
}

pub(super) fn filesystem_optional_line(line: Option<u64>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::u64()),
        SchemaValue::Option {
            inner: line.map(|line| Box::new(SchemaValue::U64(line))),
        },
    )
}

pub(super) fn filesystem_cursor_none() -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "byte-offset".to_string(),
                body: SchemaType::u64(),
                metadata: Default::default(),
            },
            golem_common::schema::NamedFieldType {
                name: "line".to_string(),
                body: SchemaType::u64(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Option { inner: None },
    )
}

pub(super) async fn invoke_filesystem_tool(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definitions: &BTreeMap<ToolName, golem_common::schema::tool::Tool>,
    tool_name: &str,
    input: TypedSchemaValue,
) -> anyhow::Result<
    Result<
        Option<SchemaValue>,
        golem_common::model::oplog::payload::types::SerializableToolRpcError,
    >,
> {
    let tool_name = ToolName::try_from(tool_name).unwrap();
    let definition = &definitions[&tool_name];
    let command_index = definition
        .command_index_by_path(&[])
        .expect("filesystem tool command exists");
    let input_schema = definition.canonical_input_record_schema(command_index)?;
    let (provided_schema, provided_value) = input.into_parts();
    let SchemaType::Record {
        fields: provided_fields,
        ..
    } = provided_schema.root
    else {
        anyhow::bail!("test tool input schema must be a record");
    };
    let SchemaValue::Record {
        fields: provided_values,
    } = provided_value
    else {
        anyhow::bail!("test tool input value must be a record");
    };
    anyhow::ensure!(
        provided_fields.len() == provided_values.len(),
        "test tool input schema/value field counts differ"
    );
    let mut values_by_name = BTreeMap::new();
    for (field, value) in provided_fields.into_iter().zip(provided_values) {
        anyhow::ensure!(
            values_by_name.insert(field.name.clone(), value).is_none(),
            "duplicate test tool input field '{}'",
            field.name
        );
    }
    let SchemaType::Record {
        fields: canonical_fields,
        ..
    } = &input_schema.root
    else {
        anyhow::bail!("canonical tool input schema must be a record");
    };
    let mut canonical_values = Vec::with_capacity(canonical_fields.len());
    for field in canonical_fields {
        canonical_values.push(
            values_by_name
                .remove(&field.name)
                .ok_or_else(|| anyhow::anyhow!("missing test tool input field '{}'", field.name))?,
        );
    }
    anyhow::ensure!(
        values_by_name.is_empty(),
        "unexpected test tool input fields: {}",
        values_by_name
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    );
    let input_value = SchemaValue::Record {
        fields: canonical_values,
    };
    let output = executor
        .invoke_external_tool(
            worker_id,
            fingerprint,
            IdempotencyKey::fresh(),
            tool_name,
            Vec::new(),
            TypedSchemaValue::new(input_schema, input_value),
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result } = output.result else {
        anyhow::bail!("expected external tool result, got {output:?}");
    };
    Ok(result.map(|result| result.result.map(|value| value.into_parts().1)))
}

pub(super) async fn invoke_filesystem_tool_success(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definitions: &BTreeMap<ToolName, golem_common::schema::tool::Tool>,
    tool_name: &str,
    input: TypedSchemaValue,
) -> anyhow::Result<SchemaValue> {
    match invoke_filesystem_tool(
        executor,
        worker_id,
        fingerprint,
        caller,
        definitions,
        tool_name,
        input,
    )
    .await?
    {
        Ok(Some(value)) => Ok(value),
        Ok(None) => anyhow::bail!("filesystem tool '{tool_name}' returned no value"),
        Err(error) => anyhow::bail!("filesystem tool '{tool_name}' failed: {error:?}"),
    }
}

pub(super) async fn invoke_cli_tool(
    executor: &TestWorkerExecutor,
    caller_component: &golem_common::model::component::ComponentDto,
    agent_name: &str,
    tool_name: &str,
    cwd: &str,
    args: Vec<&str>,
) -> anyhow::Result<CliToolEvidence> {
    executor
        .invoke_and_await_agent(
            caller_component,
            &agent_key!("ToolStreamingCaller", agent_name),
            "builtin_cli",
            data_value!(tool_name, cwd, args),
        )
        .await?
        .into_typed()
}

/// Installs on `deployment` a middleware chain of `tool_name` for `agent_type`, whose
/// middlewares `middleware_definitions` come from the stored `component`.
pub(super) fn install_middleware_chain(
    deployment: &mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
    component: &ComponentDto,
    middleware_definitions: &[ToolMiddleware],
    occurrences: Vec<(&str, TypedSchemaValue)>,
) {
    install_middleware_chain_from_source(
        deployment,
        agent_type,
        tool_name,
        component.id,
        component.revision,
        &component.component_name.0,
        middleware_definitions,
        occurrences,
    );
}

/// [`install_middleware_chain`] for a middleware source whose recorded component name differs
/// from the stored component's name, or that has no stored component at hand.
#[allow(clippy::too_many_arguments)]
pub(super) fn install_middleware_chain_from_source(
    deployment: &mut ToolDeploymentState,
    _agent_type: &AgentTypeName,
    tool_name: &ToolName,
    middleware_component_id: golem_common::model::component::ComponentId,
    middleware_component_revision: ComponentRevision,
    middleware_component_name: &str,
    middleware_definitions: &[ToolMiddleware],
    occurrences: Vec<(&str, TypedSchemaValue)>,
) {
    let mut effective_definition = deployment.registered_tools[tool_name]
        .registration
        .definition
        .clone();
    let owner_account_id = deployment.registered_tools[tool_name]
        .registration
        .owner_account_id;
    let account_email = AccountEmail::new("middleware@golem");
    let registrations = middleware_definitions
        .iter()
        .map(|definition| {
            let name = ToolMiddlewareName::try_from(definition.name.as_str()).unwrap();
            let registration = RegisteredToolMiddleware {
                deployment_revision: deployment.deployment_revision,
                release_id: None,
                definition: definition.clone(),
                provision: ToolProvisionConfig::default(),
                source: ToolMiddlewareSource::Component {
                    component_id: middleware_component_id,
                    component_revision: middleware_component_revision,
                    component_name: ComponentName(middleware_component_name.to_string()),
                },
                owner_account_id,
                owner_account_email: account_email.clone(),
                metadata_version: "0.1.0".to_string(),
                metadata_digest: Default::default(),
            };
            (name, registration)
        })
        .collect::<BTreeMap<_, _>>();
    let mut compiled_occurrences = occurrences
        .into_iter()
        .rev()
        .map(|(name, parameters)| {
            let name = ToolMiddlewareName::try_from(name).unwrap();
            let middleware = registrations[&name].clone();
            let (expected_definition, presented_definition) = match &middleware.definition.scope {
                ToolMiddlewareScope::Universal => (None, None),
                ToolMiddlewareScope::Monomorphic(scope) => {
                    (scope.expected.clone(), Some(scope.presented.clone()))
                }
            };
            let next_effective_definition = effective_definition.clone();
            let compatibility = expected_definition.as_ref().map(|expected| {
                golem_common::schema::tool::compatibility::compile_tool_compatibility(
                    expected,
                    &next_effective_definition,
                    golem_common::schema::tool::compatibility::ToolCompatibilityMode::StructuralSubtype,
                )
                .expect("fixture contracts must be compatible")
            });
            if let Some(presented) = &presented_definition {
                effective_definition = presented.clone();
            }
            CompiledToolMiddlewareOccurrence {
                middleware,
                parameters,
                provision: ToolProvisionConfig::default(),
                config_keys_readable: Default::default(),
                secret_keys_readable: SecretKeyScope::All,
                secret_keys_revealable: SecretKeyScope::All,
                filesystem_access: ToolFilesystemAccess::Unset,
                expected_definition,
                presented_definition,
                next_effective_definition,
                compatibility,
            }
        })
        .collect::<Vec<_>>();
    compiled_occurrences.reverse();
    deployment.registered_tool_middlewares.extend(registrations);
    deployment.tool_declaration_middleware_chains.insert(
        tool_name.clone(),
        golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain {
            deployment_revision: deployment.deployment_revision,
            tool_name: tool_name.clone(),
            effective_definition,
            occurrences: compiled_occurrences,
        },
    );
}

pub(super) fn empty_middleware_parameters(definition: &ToolMiddleware) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record { fields: vec![] },
    )
}

pub(super) fn parameterized_middleware_parameters(definition: &ToolMiddleware) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String("typed-prefix".to_string()),
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::Record {
                            fields: vec![
                                SchemaValue::String("first".to_string()),
                                SchemaValue::Bool(true),
                            ],
                        },
                        SchemaValue::Record {
                            fields: vec![
                                SchemaValue::String("ignored".to_string()),
                                SchemaValue::Bool(false),
                            ],
                        },
                        SchemaValue::Record {
                            fields: vec![
                                SchemaValue::String("second".to_string()),
                                SchemaValue::Bool(true),
                            ],
                        },
                    ],
                },
            ],
        },
    )
}

pub(super) fn secret_policy_middleware_parameters(
    definition: &ToolMiddleware,
    label: &str,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record {
            fields: vec![SchemaValue::String(label.to_string())],
        },
    )
}

pub(super) fn audit_middleware_parameters(
    definition: &ToolMiddleware,
    label: &str,
    sink_url: &str,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String(label.to_string()),
                SchemaValue::String(sink_url.to_string()),
            ],
        },
    )
}

pub(super) fn output_redaction_parameters(
    definition: &ToolMiddleware,
    structured: Vec<(&str, &str, &str)>,
    stdout: Vec<(&str, &str)>,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::List {
                    elements: structured
                        .into_iter()
                        .map(|(selector, pattern, replacement)| SchemaValue::Record {
                            fields: vec![
                                SchemaValue::String(selector.to_string()),
                                SchemaValue::String(pattern.to_string()),
                                SchemaValue::String(replacement.to_string()),
                            ],
                        })
                        .collect(),
                },
                SchemaValue::List {
                    elements: stdout
                        .into_iter()
                        .map(|(pattern, replacement)| SchemaValue::Record {
                            fields: vec![
                                SchemaValue::String(pattern.to_string()),
                                SchemaValue::String(replacement.to_string()),
                            ],
                        })
                        .collect(),
                },
            ],
        },
    )
}

pub(super) fn human_approval_middleware_parameters(
    definition: &ToolMiddleware,
    request_url: &str,
    policy: &str,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String(request_url.to_string()),
                SchemaValue::String(policy.to_string()),
            ],
        },
    )
}

/// Tool defaults in the test environment, with access to the loopback fixture servers.
pub(super) fn test_tool_initial_permissions(tool_name: ToolName) -> AgentTypeInitialPermissions {
    let context = ToolPermissionMonomorphizationContext {
        account: "test@golem".into(),
        application: "test-app".try_into().unwrap(),
        environment: "test-env".try_into().unwrap(),
        tool_name,
    };
    let mut grants = default_tool_initial_permission_grants(&context);
    for loopback in ["127.0.0.1", "[::1]"] {
        grants.push(PolymorphicPermissionPattern::Network(
            PolymorphicClassPermissionPattern {
                owner: PolymorphicEmptyOwnerPattern::Concrete(EmptyOwnerPattern),
                recipient: context.recipient(),
                verb: None,
                resource: NetworkResourcePattern::parse_resource(loopback).unwrap(),
            },
        ));
    }
    AgentTypeInitialPermissions::from_patterns(grants, Vec::new(), Vec::new(), Vec::new())
}

/// Sets a declaration's authored permissions and the card that the registry issues for them.
/// Test deployments have no deployer delegation, so the issued card has no parent.
pub(super) fn set_declaration_initial_permissions(
    registration: &mut golem_common::model::tool::ToolRegistration,
    permissions: AgentTypeInitialPermissions,
) {
    registration.initial_card = Some(permissions.to_polymorphic_card());
    registration.configuration.initial_permissions = permissions;
}

pub(super) fn native_deployment_state(
    owner_account_id: AccountId,
    caller_agent_type: &str,
    mut definition: golem_common::schema::tool::Tool,
    helper_definition: golem_common::schema::tool::Tool,
) -> ToolDeploymentState {
    definition.commands.nodes[0].name = "native-streaming".to_string();
    let definition_digest =
        golem_common::model::tool_release::tool_metadata_digest("0.1.0", &definition).unwrap();
    let helper_digest =
        golem_common::model::tool_release::tool_metadata_digest("0.1.0", &helper_definition)
            .unwrap();
    let deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
    let account_email = AccountEmail::new("test@golem");
    let tool_name = ToolName::try_from("native-streaming").unwrap();
    let source = ToolSource::Host {
        host_tool_id: HostToolId::try_from("executor-native-test".to_string()).unwrap(),
        implementation_version: "1.0.0".to_string(),
    };
    let registered = RegisteredTool {
        declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
        type_id: golem_common::model::type_id::TypeId::try_from(1_u32).unwrap(),
        registration: golem_common::model::tool::ToolRegistration {
            shell: false,
            name: tool_name.clone(),
            deployment_revision,
            release_id: None,
            definition,
            configuration: golem_common::model::tool::ToolDeclarationConfig {
                tools: Default::default(),
                provision: ToolProvisionConfig::default(),
                binding: Default::default(),
                initial_permissions: test_tool_initial_permissions(tool_name.clone()),
            },
            source: source.clone(),
            owner_account_id,
            owner_account_email: account_email.clone(),
            metadata_version: "0.1.0".to_string(),
            metadata_digest: definition_digest,
            initial_card: Some(
                test_tool_initial_permissions(tool_name.clone()).to_polymorphic_card(),
            ),
        },
    };
    let agent_type = AgentTypeName(caller_agent_type.to_string());
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    };
    let mut state = ToolDeploymentState {
        deployment_revision,
        registered_tools: BTreeMap::from([(tool_name.clone(), registered)]),
        tool_bindings: BTreeMap::from([(owner.clone(), [tool_name].into_iter().collect())]),
        mcp_imports: Vec::new(),
        tool_middleware_configuration: Default::default(),
        registered_tool_middlewares: BTreeMap::new(),
        tool_declaration_middleware_chains: BTreeMap::new(),
    };
    let helper_name = ToolName::try_from("native-durable-helper").unwrap();
    let helper_source = ToolSource::Host {
        host_tool_id: HostToolId::try_from("executor-native-helper".to_string()).unwrap(),
        implementation_version: "1.0.0".to_string(),
    };
    state.registered_tools.insert(
        helper_name.clone(),
        RegisteredTool {
            declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
            type_id: golem_common::model::type_id::TypeId::try_from(2_u32).unwrap(),
            registration: golem_common::model::tool::ToolRegistration {
                shell: false,
                name: helper_name.clone(),
                deployment_revision,
                release_id: None,
                definition: helper_definition,
                configuration: golem_common::model::tool::ToolDeclarationConfig {
                    tools: Default::default(),
                    provision: ToolProvisionConfig::default(),
                    binding: Default::default(),
                    initial_permissions: test_tool_initial_permissions(helper_name.clone()),
                },
                source: helper_source.clone(),
                owner_account_id,
                owner_account_email: AccountEmail::new("test@golem"),
                metadata_version: "0.1.0".to_string(),
                metadata_digest: helper_digest,
                initial_card: Some(
                    test_tool_initial_permissions(helper_name.clone()).to_polymorphic_card(),
                ),
            },
        },
    );
    state
        .tool_bindings
        .get_mut(&owner)
        .unwrap()
        .insert(helper_name.clone());
    state
        .registered_tools
        .get_mut(&ToolName::try_from("native-streaming").unwrap())
        .unwrap()
        .registration
        .configuration
        .tools = [helper_name].into_iter().collect();
    state.tool_declaration_middleware_chains = state
        .registered_tools
        .iter()
        .map(|(name, tool)| {
            (
                name.clone(),
                golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain {
                    deployment_revision,
                    tool_name: name.clone(),
                    effective_definition: tool.registration.definition.clone(),
                    occurrences: Vec::new(),
                },
            )
        })
        .collect();
    state
}

pub(super) struct ReorderedToolActivationService {
    pub(super) inner: TestEnvironmentStateService,
    pub(super) first_deployment: std::sync::RwLock<Option<Arc<ToolDeploymentState>>>,
    pub(super) activation_calls: AtomicUsize,
    pub(super) client_admissions: AtomicUsize,
    pub(super) unavailable: AtomicBool,
    pub(super) first_call_blocked: tokio::sync::Notify,
    pub(super) release_first_call: tokio::sync::Notify,
}

impl Default for ReorderedToolActivationService {
    fn default() -> Self {
        Self {
            inner: TestEnvironmentStateService::default(),
            first_deployment: std::sync::RwLock::new(None),
            activation_calls: AtomicUsize::new(0),
            client_admissions: AtomicUsize::new(0),
            unavailable: AtomicBool::new(false),
            first_call_blocked: tokio::sync::Notify::new(),
            release_first_call: tokio::sync::Notify::new(),
        }
    }
}

impl ReorderedToolActivationService {
    pub(super) async fn use_context(&self, context: &TestContext) {
        let identity = TestEnvironmentStateService::for_context(context)
            .get_environment_identity(context.default_environment_id)
            .await
            .unwrap()
            .unwrap();
        self.inner.set_environment_identity(identity);
    }

    pub(super) fn set_tool_deployment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
        component_id: golem_common::model::component::ComponentId,
        component_revision: ComponentRevision,
        deployment: Option<ToolDeploymentState>,
    ) {
        *self.first_deployment.write().unwrap() = deployment.as_ref().map(|deployment| {
            let mut deployment = deployment.clone();
            deployment.tool_bindings.clear();
            Arc::new(deployment)
        });
        self.inner.set_tool_deployment(
            environment_id,
            component_id,
            component_revision,
            deployment,
        );
    }

    pub(super) fn activation_calls(&self) -> usize {
        self.activation_calls.load(Ordering::SeqCst)
    }

    pub(super) async fn wait_for_first_call_to_block(&self) {
        self.first_call_blocked.notified().await;
    }

    pub(super) fn release_first_call(&self) {
        self.release_first_call.notify_one();
    }
}

#[async_trait::async_trait]
impl EnvironmentStateService for ReorderedToolActivationService {
    async fn get_agent_deployment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
        agent_type: &AgentTypeName,
    ) -> Result<
        Option<golem_service_base::model::AgentDeploymentDetails>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner
            .get_agent_deployment(environment_id, agent_type)
            .await
    }

    async fn get_agent_secrets(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) -> Result<
        HashMap<
            golem_common::model::agent_secret::CanonicalAgentSecretPath,
            golem_service_base::model::agent_secret::AgentSecret,
        >,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner.get_agent_secrets(environment_id).await
    }

    async fn get_agent_secret_revision(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
        owner: golem_common::model::agent_secret::AgentSecretOwner,
        agent_secret_id: golem_common::model::agent_secret::AgentSecretId,
        path: golem_common::model::agent_secret::CanonicalAgentSecretPath,
        selector: golem_common::model::agent_secret::AgentSecretRevisionSelector,
        mode: golem_common::model::agent_secret::AgentSecretReadMode,
    ) -> Result<
        Option<golem_service_base::model::agent_secret::AgentSecret>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner
            .get_agent_secret_revision(environment_id, owner, agent_secret_id, path, selector, mode)
            .await
    }

    async fn get_retry_policies(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) -> Result<
        Vec<golem_common::model::retry_policy::NamedRetryPolicy>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner.get_retry_policies(environment_id).await
    }

    async fn get_environment_identity(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Option<golem_common::model::environment::EnvironmentIdentity>, WorkerExecutorError>
    {
        self.inner.get_environment_identity(environment_id).await
    }

    async fn get_live_tool_deployment_state(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
        _component_id: golem_common::model::component::ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Option<Arc<ToolDeploymentState>>, ToolDiscoveryError> {
        self.get_current_tool_deployment_state(environment_id).await
    }

    async fn get_current_tool_deployment_state(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Option<Arc<ToolDeploymentState>>, ToolDiscoveryError> {
        self.ordered_lookup(environment_id, None).await
    }

    async fn get_tool_deployment_state_at_revision(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
    ) -> Result<Arc<ToolDeploymentState>, ToolDiscoveryError> {
        self.ordered_lookup(environment_id, Some(deployment_revision))
            .await?
            .ok_or(ToolDiscoveryError::MissingDeploymentRevision {
                environment_id,
                deployment_revision,
            })
    }
}

impl ReorderedToolActivationService {
    /// Client admissions read the current deployment; executor activations read the deployment
    /// at their admitted revision. Both count as activation lookups and share the reordering.
    async fn ordered_lookup(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: Option<DeploymentRevision>,
    ) -> Result<Option<Arc<ToolDeploymentState>>, ToolDiscoveryError> {
        let inner = async || match deployment_revision {
            Some(revision) => self
                .inner
                .get_tool_deployment_state_at_revision(environment_id, revision)
                .await
                .map(Some),
            None => {
                self.inner
                    .get_current_tool_deployment_state(environment_id)
                    .await
            }
        };
        if self.unavailable.load(Ordering::SeqCst) {
            self.activation_calls.fetch_add(1, Ordering::SeqCst);
            return Err(ToolDiscoveryError::Retrieval(WorkerExecutorError::runtime(
                "discovery unavailable",
            )));
        }
        let ordinal = self.activation_calls.fetch_add(1, Ordering::SeqCst);
        let client_admissions = self.client_admissions.load(Ordering::SeqCst);
        if ordinal < client_admissions {
            return inner().await;
        }
        match ordinal - client_admissions {
            0 => {
                self.first_call_blocked.notify_one();
                self.release_first_call.notified().await;
                Ok(self.first_deployment.read().unwrap().clone())
            }
            1 => inner().await,
            ordinal => panic!(
                "replay unexpectedly performed tool activation lookup number {}",
                ordinal + 1
            ),
        }
    }
}

pub(super) fn assert_evidence(
    evidence: &StreamEvidence,
    output: &[u8],
    chunks_read: u32,
    bytes_read: u64,
) {
    assert_eq!(evidence.output, output);
    assert_eq!(evidence.chunks_read, chunks_read);
    assert_eq!(evidence.bytes_read, bytes_read);
    assert!(!evidence.output_closed);
    assert_eq!(evidence.completion, "ok");
}

#[derive(Default)]
pub(super) struct NativeOrderEffectGate {
    pub(super) hold_next: std::sync::atomic::AtomicBool,
    pub(super) attempts: AtomicUsize,
    pub(super) arrived: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) keys: std::sync::Mutex<std::collections::HashSet<String>>,
}

/// The native-order HTTP stub. Dropping it (or its `server`) stops the server.
pub(super) struct NativeOrderHttpServer {
    pub(super) port: u16,
    pub(super) server: LocalHttpServer,
    pub(super) effects: Arc<AtomicUsize>,
}

pub(super) async fn start_native_order_http_server(
    gate: Option<Arc<NativeOrderEffectGate>>,
) -> NativeOrderHttpServer {
    let requests = Arc::new(AtomicUsize::new(0));
    let route_requests = requests.clone();
    let app = Router::new().route(
        "/",
        post(move |headers: axum::http::HeaderMap| {
            let requests = route_requests.clone();
            let gate = gate.clone();
            async move {
                if let Some(gate) = gate {
                    gate.attempts.fetch_add(1, Ordering::SeqCst);
                    let key = headers
                        .get("idempotency-key")
                        .expect("durable HTTP effect has a key")
                        .to_str()
                        .unwrap()
                        .to_string();
                    if gate.keys.lock().unwrap().insert(key) {
                        requests.fetch_add(1, Ordering::SeqCst);
                    }
                    if gate.hold_next.swap(false, Ordering::SeqCst) {
                        gate.arrived.notify_one();
                        gate.release.notified().await;
                    }
                } else {
                    requests.fetch_add(1, Ordering::SeqCst);
                }
                axum::http::StatusCode::NO_CONTENT
            }
        }),
    );
    let server = LocalHttpServer::serve(app)
        .await
        .expect("bind native-order HTTP server");
    NativeOrderHttpServer {
        port: server.port(),
        server,
        effects: requests,
    }
}

/// Checks that a tool invocation failed with the custom tool error `expected_name`. `what` names
/// the tool in the failure message, as in "filesystem tool" or "web-fetch".
pub(super) fn assert_tool_error(
    result: Result<Option<SchemaValue>, SerializableToolRpcError>,
    expected_name: &str,
    what: &str,
) -> anyhow::Result<()> {
    match result {
        Err(SerializableToolRpcError::RemoteToolError(error)) => match error.as_ref() {
            SerializableToolError::CustomError(error) if error.name == expected_name => Ok(()),
            other => anyhow::bail!("expected {what} error '{expected_name}', got {other:?}"),
        },
        other => anyhow::bail!("expected {what} error '{expected_name}', got {other:?}"),
    }
}

/// The host function that runs a tool or middleware entity body.
pub(super) const ENTITY_INVOKE_FN: &str = "golem::entity::invoke";

/// The host function that writes one chunk of a tool's output stream.
pub(super) const TOOL_OUTPUT_WRITE_FN: &str = "golem::tool::streams::tool-output-writer::write";
pub const TOOL_OUTPUT_FAIL_FN: &str = "golem::tool::streams::tool-output-writer::fail";

/// The host function that generates a durable idempotency key.
pub(super) const IDEMPOTENCY_KEY_FN: &str = "golem::api::generate_idempotency-key";

/// How long a held failure election or reconstruction validation must keep the future that
/// waits for it pending.
pub(super) const ELECTION_PENDING_WINDOW: Duration = Duration::from_millis(250);

/// How long the executor waits before it retries a memory acquisition in the attachment-pressure
/// tests.
pub(super) const ATTACHMENT_ACQUIRE_RETRY_DELAY: Duration = Duration::from_millis(25);

/// The executor's suspend-check interval in the tests that suspend an owner while it waits on a
/// clock.
pub(super) const SUSPEND_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// How long a call that replays after a restart may take.
pub(super) const RESTART_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a test watches a call, a callback or an effect that must stay pending.
pub(super) const QUIET_WINDOW: Duration = Duration::from_millis(200);

/// Limits tool attachments to `max_attachment_bytes` and gives the executor a memory pool of
/// exactly `pool_bytes`, which only the agents' memory requirements fill, with a retry delay of
/// [`ATTACHMENT_ACQUIRE_RETRY_DELAY`].
pub(super) fn configure_attachment_pool(
    config: &mut GolemConfig,
    max_attachment_bytes: usize,
    pool_bytes: u64,
) {
    config.limits.max_tool_attachment_bytes = max_attachment_bytes;
    config.memory.system_memory_override = Some(pool_bytes);
    config.memory.worker_memory_ratio = 1.0;
    config.memory.component_size_coefficient = 0.0;
    config.memory.acquire_retry_delay = ATTACHMENT_ACQUIRE_RETRY_DELAY;
}

/// Reaches the next arrivals at the named checkpoints, which may come in any order.
pub(super) async fn reach_checkpoints(
    checkpoints: &mut CrashCheckpointServer,
    names: &[&str],
) -> anyhow::Result<HashMap<String, CrashCheckpoint>> {
    let mut received = HashMap::new();
    while received.len() < names.len() {
        let arrival = tokio::time::timeout(SETTLE_TIMEOUT, checkpoints.recv())
            .await
            .map_err(|_| anyhow::anyhow!("checkpoints {names:?} timed out"))?
            .ok_or_else(|| anyhow::anyhow!("checkpoint server stopped"))?;
        anyhow::ensure!(
            names.contains(&arrival.name.as_str()) && !received.contains_key(&arrival.name),
            "unexpected checkpoint {} while waiting for {names:?}",
            arrival.name
        );
        received.insert(arrival.name.clone(), arrival);
    }
    Ok(received)
}

/// The agent environment that connects the provider to `provider` (prefix `PROVIDER`) and the
/// caller to `caller` (prefix `CALLER`).
pub(super) fn provider_and_caller_env(
    provider: &CrashCheckpointServer,
    caller: &CrashCheckpointServer,
) -> HashMap<String, String> {
    provider
        .agent_env("PROVIDER")
        .into_iter()
        .chain(caller.agent_env("CALLER"))
        .collect()
}

/// Asserts that no transient stream identity (attachment, endpoint or resource key) appears in
/// the serialized oplog. `context` names the oplog in the failure message.
pub(super) fn assert_no_transient_stream_identity(
    oplog: &[PublicOplogEntryWithIndex],
    context: &str,
) -> anyhow::Result<()> {
    let serialized = serde_json::to_string(oplog)?;
    for forbidden in ["attachment-id", "endpoint-id", "resource-key"] {
        assert!(
            !serialized.contains(forbidden),
            "transient stream identity `{forbidden}` must not be durable: {context}"
        );
    }
    Ok(())
}

/// A retry policy of `max_attempts` attempts with a delay of 1 ms and no jitter.
pub(super) fn fast_retry(max_attempts: u32) -> RetryConfig {
    RetryConfig {
        max_attempts,
        min_delay: std::time::Duration::from_millis(1),
        max_delay: std::time::Duration::from_millis(1),
        multiplier: 1.0,
        max_jitter_factor: None,
    }
}

/// When the agent has active entity metadata, asserts that it holds no tool operation and no slot
/// invocation, then waits until its lane is empty. Absent metadata passes.
///
/// Tool children settle before the result of their owner is published, so nothing of them may be
/// left. The lane also holds the owner's own invocation, which ends only when its background work
/// has drained, after the result.
pub(super) async fn assert_no_active_tool_work(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
) {
    if let Some(active) = executor.active_entity_metadata(agent_id).await {
        assert!(active.tool_operations.operations.is_empty());
        assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
    }
    let what = "the owner's lane to empty after its background work";
    spin_until(SETTLE_TIMEOUT, what, || async {
        let active = executor.active_entity_metadata(agent_id).await;
        if active
            .as_ref()
            .is_none_or(|active| active.lane.active_invocation_count == 0)
        {
            Ok(Ok(()))
        } else {
            Ok(Err(format!("active metadata: {active:#?}")))
        }
    })
    .await
    .unwrap_or_else(|error| panic!("{error:#}"));
}

/// Waits for the next promise checkpoint, asserts that it is `name`, then waits until the agent
/// awaits its promise, and returns the checkpoint.
pub(super) async fn reach_awaiting_promise(
    checkpoints: &mut PromiseCheckpointServer,
    executor: &TestWorkerExecutor,
    agent_id: &AgentId,
    name: &str,
) -> anyhow::Result<PromiseCheckpoint> {
    let checkpoint = checkpoints.reach(name).await?;
    wait_for_promise_checkpoint_to_await(executor, agent_id, &checkpoint).await?;
    Ok(checkpoint)
}

/// Whether `entry` is the `Start` of the host function `function_name`.
pub(super) fn is_start_of(entry: &PublicOplogEntry, function_name: &str) -> bool {
    matches!(entry, PublicOplogEntry::Start(params) if params.function_name == function_name)
}

pub(super) async fn wait_for_promise_checkpoint_to_await(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
    checkpoint: &PromiseCheckpoint,
) -> anyhow::Result<()> {
    let what = format!(
        "`{}` promise checkpoint to enter its durable wait",
        checkpoint.name
    );
    within(
        SETTLE_TIMEOUT,
        &what,
        spin_until(SETTLE_TIMEOUT, &what, || async {
            // A resident owner can park with a buffered Start; oplog reads only see commits.
            executor.commit_oplog(worker_id).await?;
            let oplog = executor
                .get_oplog(
                    &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
                    OplogIndex::INITIAL,
                )
                .await?;
            let checkpoint_parent = oplog.iter().find_map(|entry| {
                (entry.oplog_index == checkpoint.oplog_index).then(|| match &entry.entry {
                    PublicOplogEntry::Start(parameters)
                        if parameters.function_name == "golem::api::create_promise" =>
                    {
                        Ok(parameters.parent_start_index)
                    }
                    other => Err(anyhow::anyhow!(
                        "promise checkpoint `{}` announced index {} for {}",
                        checkpoint.name,
                        checkpoint.oplog_index,
                        describe_public_entry(other)
                    )),
                })
            });
            let Some(checkpoint_parent) = checkpoint_parent else {
                return Ok(Err(format!(
                    "no entry at the checkpoint index {}",
                    checkpoint.oplog_index
                )));
            };
            let checkpoint_parent = checkpoint_parent?;
            if oplog.iter().any(|entry| {
                entry.oplog_index > checkpoint.oplog_index
                    && matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(parameters)
                            if parameters.function_name == "golem::api::get_promise_result"
                                && parameters.parent_start_index == checkpoint_parent
                    )
            }) {
                Ok(Ok(()))
            } else {
                Ok(Err(
                    "no get_promise_result Start of the checkpoint's parent".to_string(),
                ))
            }
        }),
    )
    .await??;
    Ok(())
}

pub(super) async fn wait_for_active_tool_operations(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
    expected: usize,
) -> anyhow::Result<()> {
    let what = format!("{expected} active tool operations");
    within(
        SETTLE_TIMEOUT,
        &what,
        spin_until(SETTLE_TIMEOUT, &what, || async {
            let active = executor
                .active_entity_metadata(agent_id)
                .await
                .map(|active| active.tool_operations.operations.len());
            if active == Some(expected) {
                Ok(Ok(()))
            } else {
                Ok(Err(format!("active tool operations: {active:?}")))
            }
        }),
    )
    .await??;
    Ok(())
}

pub(super) async fn wait_for_completed_entity_terminal(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
) -> anyhow::Result<OplogIndex> {
    let what = "completed entity terminal";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            // An entity `End` does not commit, and a sibling that waits commits nothing after it.
            executor.commit_oplog(worker_id).await?;
            let oplog = executor
                .get_oplog(
                    &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
                    OplogIndex::INITIAL,
                )
                .await?;
            let start_index = oplog
                .iter()
                .find(|entry| {
                    is_start_of(&entry.entry, ENTITY_INVOKE_FN)
                        && oplog.iter().any(|candidate| {
                            matches!(
                                &candidate.entry,
                                PublicOplogEntry::End(end) if end.start_index == entry.oplog_index
                            )
                        })
                })
                .map(|entry| entry.oplog_index);
            Ok(start_index.ok_or_else(|| "no golem::entity::invoke Start has an End".to_string()))
        }),
    )
    .await?
}

/// The peer of [`start_held_websocket_peer`]. Dropping it stops the peer.
pub(super) struct HeldWebSocketPeer {
    pub(super) port: u16,
    /// The number of accepted connections per request path.
    pub(super) connections: Arc<std::sync::Mutex<BTreeMap<String, usize>>>,
    _task: tokio_util::task::AbortOnDropHandle<()>,
}

/// A WebSocket peer that counts the connections it accepts per request path, sends nothing, and
/// holds every connection open until the peer stops.
pub(super) async fn start_held_websocket_peer() -> HeldWebSocketPeer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind held WebSocket peer");
    let port = listener
        .local_addr()
        .expect("held WebSocket address")
        .port();
    let connections = Arc::new(std::sync::Mutex::new(BTreeMap::<String, usize>::new()));
    let accepted = connections.clone();
    let peer = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let mut held = tokio::task::JoinSet::new();
        loop {
            let (socket, _) = listener.accept().await.expect("accept a held WebSocket");
            let accepted = accepted.clone();
            held.spawn(async move {
                let mut socket = tokio_tungstenite::accept_hdr_async(
                    socket,
                    |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     response| {
                        *accepted
                            .lock()
                            .unwrap()
                            .entry(request.uri().path().to_string())
                            .or_default() += 1;
                        Ok(response)
                    },
                )
                .await
                .expect("accept the held WebSocket handshake");
                while socket.next().await.is_some() {}
            });
        }
    }));
    HeldWebSocketPeer {
        port,
        connections,
        _task: peer,
    }
}

/// The nearest entity body of the `Start` at `index`, through its `parent_start_index` and
/// `observational_owner` chain.
pub(super) fn nearest_entity_body(
    oplog: &[PublicOplogEntryWithIndex],
    index: OplogIndex,
) -> Option<OplogIndex> {
    let start = |index: OplogIndex| {
        oplog.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if entry.oplog_index == index => Some(start),
            _ => None,
        })
    };
    let mut current = start(index)?;
    loop {
        let parent = current.parent_start_index.or(current.observational_owner)?;
        let parent_start = start(parent)?;
        if parent_start.function_name == "golem::entity::invoke" {
            return Some(parent);
        }
        current = parent_start;
    }
}

/// Checks that the entity body at `body` received a cooperative cancellation and returned: it has
/// one terminal, an `End` whose tool terminal reports cancellation. Returns the index of the `End`.
pub fn assert_cooperatively_cancelled_tool_body(
    oplog: &[PublicOplogEntryWithIndex],
    body: OplogIndex,
) -> OplogIndex {
    let body_call = oplog.call(body);
    assert!(
        body_call.ends.len() == 1 && body_call.cancellations.is_empty(),
        "the cooperative body at {body} must have one terminal, an End: {body_call:?}"
    );
    let terminal = body_call
        .end_response::<PublicToolOperationTerminal>()
        .expect("tool terminal");
    assert!(
        matches!(terminal.result, Err(SerializableToolRpcError::Cancelled)),
        "the cooperative body at {body} returns cancellation: {terminal:?}"
    );
    body_call.ends[0].oplog_index
}

/// Checks the history of a Wasm tool body that the caller cancelled while `open_call` was in
/// flight under it: the body has one `End` with a cancelled result, only the named call may
/// remain incomplete, and every invocation finishes once. HTTP upload cleanup may complete
/// successfully after the guest drops its request-body writer, when `allow_completed_upload`
/// is set. Returns the index of the body's `End`.
pub fn assert_cancelled_open_call_history(
    oplog: &[PublicOplogEntryWithIndex],
    body: OplogIndex,
    open_call: OplogIndex,
    allow_completed_upload: bool,
) -> OplogIndex {
    let body_end = assert_cooperatively_cancelled_tool_body(oplog, body);
    let open = oplog.call(open_call);
    if allow_completed_upload && open.terminal_count() == 1 {
        assert!(
            open.cancellations.is_empty(),
            "the upload must not have a Cancelled terminal: {open:?}"
        );
        let response = open
            .end_response::<HostResponseP3HttpClientRequestBodyTransmission>()
            .expect("typed upload response");
        assert_eq!(response.result, Ok(()));
        assert!(
            open.ends[0].oplog_index < body_end,
            "the upload completes before the body's End at {body_end}: {open:?}"
        );
    } else {
        assert_eq!(
            open.terminal_count(),
            0,
            "the call in flight at the cancellation must stay incomplete"
        );
    }
    OplogRules::of(oplog)
        .calls(Calls::all().except(open_call))
        .each_has(Terminals::at_least(1))
        .each_invocation_finished(Count::exactly(1))
        .check();
    body_end
}

/// The native streaming tool's metadata, with its root command named `native-streaming`.
pub(super) fn native_streaming_definition() -> golem_common::schema::tool::Tool {
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".to_string();
    streaming
}

/// The agent type of the Rust caller fixture.
pub(super) const CALLER_AGENT_TYPE: &str = "ToolStreamingCaller";
/// The WASM file name of the Rust middleware fixture.
pub(super) const RUST_MIDDLEWARE_WASM: &str = "golem_it_tool_streaming_rust_middleware_release";
/// The component name that registrations of the Rust middleware record. Several tests store the
/// component under a unique name and keep this recorded name on purpose.
pub(super) const RUST_MIDDLEWARE_RECORDED_NAME: &str = "golem-it:tool-streaming-rust-middleware";

/// The metadata that `extract_component_metadata` reads from `{wasm_name}.wasm` in the test
/// component directory.
pub(super) async fn extracted_metadata(
    deps: &WorkerExecutorTestDependencies,
    wasm_name: &str,
) -> anyhow::Result<ExtractedComponentMetadata> {
    extract_component_metadata(
        &deps.component_directory.join(format!("{wasm_name}.wasm")),
        false,
        true,
    )
    .await
}

/// An executor over a fresh [`TestEnvironmentStateService`], the stored Rust provider and caller,
/// and the provider's extracted metadata. It deploys nothing.
pub(super) struct RustProviderFixture {
    pub(super) context: TestContext,
    pub(super) environment_state: Arc<TestEnvironmentStateService>,
    pub(super) executor: TestWorkerExecutor,
    pub(super) provider: ComponentDto,
    pub(super) caller: ComponentDto,
    pub(super) provider_metadata: ExtractedComponentMetadata,
}

impl RustProviderFixture {
    /// Starts the executor with `overrides` and the fixture's environment state service, then
    /// stores the provider and the caller, in this order.
    pub(super) async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::for_context(&context));
        let executor = start_with_overrides(
            deps,
            &context,
            overrides.with_environment_state(&environment_state),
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
        let provider_metadata = extracted_metadata(deps, &provider.wasm_name).await?;
        Ok(Self {
            context,
            environment_state,
            executor,
            provider: provider_component,
            caller: caller_component,
            provider_metadata,
        })
    }

    /// The provider's tools, bound to [`CALLER_AGENT_TYPE`].
    pub(super) fn provider_deployment(&self) -> ToolDeploymentState {
        self.provider_deployment_bound_to(CALLER_AGENT_TYPE)
    }

    /// The deployment of the provider's tools, bound to the caller agent type `agent_type`.
    pub(super) fn provider_deployment_bound_to(&self, agent_type: &str) -> ToolDeploymentState {
        let mut deployment = rust_provider_deployment(
            self.context.account_id,
            &self.provider,
            self.provider_metadata.tools.clone(),
        )
        .bound_to(agent_type)
        .build();
        super::standalone_fixture::configure_standalone_declarations(&mut deployment);
        deployment
    }

    /// Makes `deployment` the tool deployment of the caller component.
    pub(super) fn deploy(&self, deployment: ToolDeploymentState) {
        self.environment_state.set_tool_deployment(
            self.context.default_environment_id,
            self.caller.id,
            self.caller.revision,
            Some(deployment),
        );
    }

    /// Removes the tool deployment of the caller component.
    pub(super) fn undeploy(&self) {
        self.environment_state.set_tool_deployment(
            self.context.default_environment_id,
            self.caller.id,
            self.caller.revision,
            None,
        );
    }

    /// Stores the Rust middleware component as `stored_name` and extracts its metadata.
    pub(super) async fn store_middleware(
        &self,
        deps: &WorkerExecutorTestDependencies,
        stored_name: &str,
    ) -> anyhow::Result<RustMiddleware> {
        RustMiddleware::store(
            &self.executor,
            &self.context.default_environment_id,
            deps,
            stored_name,
        )
        .await
    }
}

/// The stored Rust middleware component and its extracted metadata.
pub(super) struct RustMiddleware {
    pub(super) component: ComponentDto,
    pub(super) metadata: ExtractedComponentMetadata,
}

impl RustMiddleware {
    /// Stores the Rust middleware component as `stored_name` and extracts its metadata.
    pub(super) async fn store(
        executor: &TestWorkerExecutor,
        environment_id: &EnvironmentId,
        deps: &WorkerExecutorTestDependencies,
        stored_name: &str,
    ) -> anyhow::Result<Self> {
        let component = executor
            .component(environment_id, RUST_MIDDLEWARE_WASM)
            .name(stored_name)
            .store()
            .await?;
        let metadata = extracted_metadata(deps, RUST_MIDDLEWARE_WASM).await?;
        Ok(Self {
            component,
            metadata,
        })
    }

    /// The exported middleware `name`. Panics when the component does not export it.
    pub(super) fn definition(&self, name: &str) -> &ToolMiddleware {
        self.metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == name)
            .unwrap_or_else(|| panic!("the Rust middleware exports `{name}`"))
    }

    /// Installs on `deployment` a chain of `tool_name` for [`CALLER_AGENT_TYPE`] of the
    /// middlewares `names`, outermost first, each with empty parameters, recording
    /// [`RUST_MIDDLEWARE_RECORDED_NAME`] as the source component name.
    pub(super) fn install(
        &self,
        deployment: &mut ToolDeploymentState,
        tool_name: &str,
        names: &[&str],
    ) {
        self.install_for(deployment, CALLER_AGENT_TYPE, tool_name, names);
    }

    /// As [`RustMiddleware::install`], for `agent_type`.
    pub(super) fn install_for(
        &self,
        deployment: &mut ToolDeploymentState,
        agent_type: &str,
        tool_name: &str,
        names: &[&str],
    ) {
        self.install_with_for(
            deployment,
            agent_type,
            tool_name,
            names
                .iter()
                .map(|name| (*name, empty_middleware_parameters(self.definition(name))))
                .collect(),
        );
    }

    /// As [`RustMiddleware::install_for`], with the parameters of each occurrence.
    pub(super) fn install_with_for(
        &self,
        deployment: &mut ToolDeploymentState,
        agent_type: &str,
        tool_name: &str,
        occurrences: Vec<(&str, TypedSchemaValue)>,
    ) {
        install_middleware_chain_from_source(
            deployment,
            &AgentTypeName(agent_type.to_string()),
            &ToolName::try_from(tool_name).unwrap(),
            self.component.id,
            self.component.revision,
            RUST_MIDDLEWARE_RECORDED_NAME,
            &self.metadata.tool_middlewares,
            occurrences,
        );
    }
}

/// An executor over a fresh [`TestEnvironmentStateService`] and the stored caller component. It
/// deploys nothing.
pub(super) struct ToolCallerFixture {
    pub(super) context: TestContext,
    pub(super) environment_state: Arc<TestEnvironmentStateService>,
    pub(super) executor: TestWorkerExecutor,
    pub(super) caller: ComponentDto,
}

impl ToolCallerFixture {
    /// Starts the executor with `overrides` and the fixture's environment state service, then
    /// stores `caller`.
    pub(super) async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        caller: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        Self::start_with_caller(deps, last_unique_id, caller, overrides, |builder| builder).await
    }

    /// Starts the executor like [`Self::start`], and stores `caller` after `configure` changed
    /// its builder, for example the caller's grants. Tool entities use the grants of their owner.
    pub(super) async fn start_with_caller(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        caller: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
        configure: impl FnOnce(
            StoreComponentBuilder<'_, TestWorkerExecutor>,
        ) -> StoreComponentBuilder<'_, TestWorkerExecutor>,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::for_context(&context));
        let executor = start_with_overrides(
            deps,
            &context,
            overrides.with_environment_state(&environment_state),
        )
        .await?;
        let caller = configure(executor.component_dep(&context.default_environment_id, caller))
            .store()
            .await?;
        Ok(Self {
            context,
            environment_state,
            executor,
            caller,
        })
    }

    /// Stores `provider`, then extracts its metadata.
    pub(super) async fn store_provider(
        &self,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
    ) -> anyhow::Result<StoredToolProvider> {
        let component = self
            .executor
            .component_dep(&self.context.default_environment_id, provider)
            .store()
            .await?;
        let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
        Ok(StoredToolProvider {
            component,
            metadata,
        })
    }

    /// Makes `deployment` the tool deployment of the caller component.
    pub(super) fn deploy(&self, deployment: ToolDeploymentState) {
        self.environment_state.set_tool_deployment(
            self.context.default_environment_id,
            self.caller.id,
            self.caller.revision,
            Some(deployment),
        );
    }
}

/// A stored tool provider component and its extracted metadata.
pub(super) struct StoredToolProvider {
    pub(super) component: ComponentDto,
    pub(super) metadata: ExtractedComponentMetadata,
}

impl StoredToolProvider {
    /// All tools of the provider, bound to `agent_type`.
    pub(super) fn deployment(
        &self,
        account_id: AccountId,
        agent_type: &str,
    ) -> ToolDeploymentState {
        ToolDeployment::new(account_id, &self.component)
            .tools(self.metadata.tools.clone())
            .bound_to(agent_type)
            .build()
    }
}

/// Sets the filesystem access of every tool declaration of `deployment` to `access`.
pub(super) fn set_filesystem_access(
    deployment: &mut ToolDeploymentState,
    access: ToolFilesystemAccess,
) {
    for tool in deployment.registered_tools.values_mut() {
        tool.registration.configuration.binding.filesystem_access = access;
    }
}

/// Sets the filesystem access of the declaration of `tool_name` to `access`.
pub(super) fn set_tool_filesystem_access(
    deployment: &mut ToolDeploymentState,
    tool_name: &str,
    access: ToolFilesystemAccess,
) {
    deployment
        .registered_tools
        .get_mut(&ToolName::try_from(tool_name).unwrap())
        .unwrap()
        .registration
        .configuration
        .binding
        .filesystem_access = access;
}

/// Adds the registered tools and the tool bindings of `other` to `into`. An entry of `other`
/// replaces an entry of `into` with the same key.
pub(super) fn merge_deployment(into: &mut ToolDeploymentState, other: ToolDeploymentState) {
    into.registered_tools.extend(other.registered_tools);
    into.tool_declaration_middleware_chains
        .extend(other.tool_declaration_middleware_chains);
    for (owner, bindings) in other.tool_bindings {
        into.tool_bindings
            .entry(owner)
            .or_default()
            .extend(bindings);
    }
}

/// Calls `streaming no-stream` with `input` from outside `agent_id`, with a fresh invocation
/// context and no scope card.
pub(super) async fn invoke_no_stream(
    executor: &TestWorkerExecutor,
    agent_id: &AgentId,
    fingerprint: AgentFingerprint,
    idempotency_key: IdempotencyKey,
    input: TypedSchemaValue,
    caller: golem_common::model::caller::Caller,
) -> Result<AgentInvocationOutput, WorkerExecutorError> {
    executor
        .invoke_external_tool(
            agent_id,
            fingerprint,
            idempotency_key,
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input,
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await
}

/// The string of a successful external tool result. Fails with `what` otherwise.
pub(super) fn expect_string_tool_result(
    output: AgentInvocationOutput,
    what: &str,
) -> anyhow::Result<String> {
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = output.result else {
        anyhow::bail!("expected {what} external tool result, got {output:?}");
    };
    let Some(SchemaValue::String(value)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected a {what} string result");
    };
    Ok(value)
}

/// Awaits `call` for at most [`SETTLE_TIMEOUT`]. On a timeout, fails with `what` and the active
/// entity metadata of `owner`.
pub(super) async fn report_active_on_timeout<T>(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
    what: &str,
    call: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout(SETTLE_TIMEOUT, call).await {
        Ok(result) => result,
        Err(_) => {
            let active = executor.active_entity_metadata(owner).await;
            anyhow::bail!("{what} timed out; active metadata: {active:#?}")
        }
    }
}

/// The oplog index of the `AgentInvocationFinished` of `invocation`.
pub(super) fn after_return_finished(
    oplog: &[PublicOplogEntryWithIndex],
    invocation: &InvocationId,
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

/// The oplog indexes of the `AgentInvocationSettled` entries of `invocation`.
pub(super) fn after_return_settled(
    oplog: &[PublicOplogEntryWithIndex],
    invocation: &InvocationId,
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
pub(super) fn after_return_tool_starts(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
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

pub(super) async fn start_probe_effect_server() -> (
    u16,
    tokio::sync::mpsc::UnboundedReceiver<String>,
    tokio::task::JoinHandle<()>,
) {
    async fn effect(
        Path(value): Path<String>,
        State(effects): State<tokio::sync::mpsc::UnboundedSender<String>>,
    ) -> axum::http::StatusCode {
        effects.send(value).expect("record middleware probe effect");
        axum::http::StatusCode::NO_CONTENT
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (effects, received) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/{value}", post(effect))
                .with_state(effects),
        )
        .await
        .expect("serve middleware probe effects");
    });
    (port, received, task)
}

pub(super) fn assert_one_terminal_before_finished(
    oplog: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
    finished: OplogIndex,
) {
    let call = oplog.call(start);
    let terminals = call
        .ends
        .iter()
        .chain(&call.cancellations)
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(
        terminals.len(),
        1,
        "entity {start} must settle exactly once before Finished"
    );
    assert!(terminals[0].oplog_index < finished);
    let opening = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(parameters) if entry.oplog_index == start => {
                parameters.span_started.as_ref()
            }
            _ => None,
        })
        .expect("entity Start carries its span opening");
    let (closing, expected_outcome) = match &terminals[0].entry {
        PublicOplogEntry::End(end) => (
            end.span_finished.as_ref(),
            golem_common::model::oplog::PublicSpanOutcome::Completed,
        ),
        PublicOplogEntry::Cancelled(cancelled) => (
            cancelled.span_finished.as_ref(),
            golem_common::model::oplog::PublicSpanOutcome::Cancelled,
        ),
        _ => unreachable!(),
    };
    let closing = closing.expect("entity terminal carries its span close");
    assert_eq!(closing.span_id, opening.span_id);
    assert_eq!(closing.outcome, expected_outcome);
    assert!(closing.finished_at >= opening.started_at);

    let entry = oplog
        .iter()
        .find(|entry| entry.oplog_index == start)
        .unwrap();
    let PublicOplogEntryAttribution::Entity(entity) = &entry.attribution else {
        panic!("entity Start must have entity attribution");
    };
    if let Some(parent) = entity.ancestors.last() {
        let parent_opening = oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(parameters) if entry.oplog_index == parent.start_index => {
                    parameters.span_started.as_ref()
                }
                _ => None,
            })
            .expect("parent entity Start carries its span opening");
        assert_eq!(opening.trace_id, parent_opening.trace_id);
        assert_eq!(
            opening.parent_span_id.as_ref(),
            Some(&parent_opening.span_id)
        );
    }
}

pub(super) fn oidc_principal(subject: &str) -> golem_common::model::caller::Caller {
    callers::user_with_claims("https://rate-limit.test", subject, "{}")
}

/// The `MIDDLEWARE_PROBE_EFFECT_PORT` server of the Rust middleware fixture. It records the value
/// of every `POST /{value}` in `effects`. Dropping it stops the server.
pub(super) struct ProbeEffectServer {
    pub(super) effects: tokio::sync::mpsc::UnboundedReceiver<String>,
    server: LocalHttpServer,
}

impl ProbeEffectServer {
    pub(super) async fn start() -> anyhow::Result<Self> {
        async fn effect(
            Path(value): Path<String>,
            State(effects): State<tokio::sync::mpsc::UnboundedSender<String>>,
        ) -> axum::http::StatusCode {
            effects.send(value).expect("record middleware probe effect");
            axum::http::StatusCode::NO_CONTENT
        }
        let (effects, received) = tokio::sync::mpsc::unbounded_channel();
        let server = LocalHttpServer::serve(
            Router::new()
                .route("/{value}", post(effect))
                .with_state(effects),
        )
        .await?;
        Ok(Self {
            effects: received,
            server,
        })
    }

    /// The `MIDDLEWARE_PROBE_EFFECT_PORT` environment variable of the provider.
    pub(super) fn env(&self) -> HashMap<String, String> {
        HashMap::from([(
            "MIDDLEWARE_PROBE_EFFECT_PORT".to_string(),
            self.server.port().to_string(),
        )])
    }
}

/// The tool of the Rust provider that the middleware probe chains wrap.
pub(super) const PROBE_TOOL: &str = "middleware-probe";

/// A [`RustProviderFixture`] with the Rust middleware stored as
/// `golem-it:tool-streaming-middleware-step-acceptance`, and the provider deployment with a
/// chain of [`PROBE_TOOL`] of the middlewares `names`, outermost first. It deploys nothing.
pub(super) struct ProbeChain {
    pub(super) fixture: RustProviderFixture,
    pub(super) middleware: RustMiddleware,
    pub(super) deployment: ToolDeploymentState,
}

impl ProbeChain {
    pub(super) async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
        names: &[&str],
    ) -> anyhow::Result<Self> {
        let fixture =
            RustProviderFixture::start(deps, last_unique_id, provider, caller, overrides).await?;
        let middleware = fixture
            .store_middleware(deps, "golem-it:tool-streaming-middleware-step-acceptance")
            .await?;
        let mut deployment = fixture.provider_deployment();
        middleware.install(&mut deployment, PROBE_TOOL, names);
        Ok(Self {
            fixture,
            middleware,
            deployment,
        })
    }
}

/// The binding owner of `agent_type`.
pub(super) fn agent_type_owner(agent_type: &str) -> ToolBindingOwner {
    ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName(agent_type.to_string()),
    }
}

/// The middleware occurrences of the canonical declaration chain of `tool_name`, outermost
/// first. Panics when `deployment` has no such chain.
pub(super) fn chain_occurrences_mut<'a>(
    deployment: &'a mut ToolDeploymentState,
    _owner: &ToolBindingOwner,
    tool_name: &str,
) -> &'a mut Vec<CompiledToolMiddlewareOccurrence> {
    &mut deployment
        .tool_declaration_middleware_chains
        .get_mut(&ToolName::try_from(tool_name).unwrap())
        .expect("the tool has a middleware chain")
        .occurrences
}

/// An environment secret at the one-segment `path` with the string `value`.
pub(super) fn environment_string_secret(
    environment_id: EnvironmentId,
    path: &str,
    value: &str,
) -> AgentSecret {
    AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id,
        path: CanonicalAgentSecretPath(vec![path.to_string()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String(value.to_string())),
    }
}

/// Calls `replay_probe` of the caller agent `agent`, which replays the agent and returns a
/// marker.
pub(super) async fn replay_probe(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
) -> anyhow::Result<String> {
    executor
        .invoke_and_await_agent(component, agent, "replay_probe", data_value!())
        .await?
        .into_typed()
}

/// Asserts that `oplog` has no `Error` entry. `what` names the history in the failure.
pub(super) fn assert_no_error_entries(oplog: &[PublicOplogEntryWithIndex], what: &str) {
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "{what} has an Error entry: {oplog:#?}"
    );
}

/// Waits, for at most [`SETTLE_TIMEOUT`], until `owner` has no tool operation, no active lane
/// invocation and no slot invocation.
pub(super) async fn wait_for_no_active_tool_work(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
    what: &str,
) -> anyhow::Result<()> {
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            let active = executor.active_entity_metadata(owner).await;
            if active.as_ref().is_none_or(|active| {
                active.tool_operations.operations.is_empty()
                    && active.lane.active_invocation_count == 0
                    && active.slots.iter().all(|slot| slot.invocations.is_empty())
            }) {
                Ok(Ok(()))
            } else {
                Ok(Err(format!("active metadata: {active:#?}")))
            }
        }),
    )
    .await?
}

/// The bytes of the WASM of `component`.
pub(super) async fn component_wasm_bytes(
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
) -> anyhow::Result<Arc<Vec<u8>>> {
    Ok(Arc::new(
        tokio::fs::read(
            deps.component_directory
                .join(format!("{}.wasm", component.wasm_name)),
        )
        .await?,
    ))
}

/// The `wrap_component_service` override of [`TestExecutorOverrides`].
type WrapComponentService =
    dyn Fn(Arc<dyn ComponentService>) -> Arc<dyn ComponentService> + Send + Sync;

/// A component service that serves the component named `gc-disposal-provider` from `bytes`,
/// with its schedule data marker set to the current `schedule`. It passes every other call to
/// `inner`.
pub(super) struct DisposalScheduleComponentService {
    pub(super) inner: Arc<dyn ComponentService>,
    pub(super) bytes: Arc<Vec<u8>>,
    pub(super) schedule: Arc<AtomicUsize>,
}

impl DisposalScheduleComponentService {
    /// The `wrap_component_service` override that wraps the executor's component service.
    pub(super) fn wrapper(
        bytes: Arc<Vec<u8>>,
        schedule: Arc<AtomicUsize>,
    ) -> Arc<WrapComponentService> {
        Arc::new(move |inner| {
            Arc::new(DisposalScheduleComponentService {
                inner,
                bytes: bytes.clone(),
                schedule: schedule.clone(),
            })
        })
    }
}

#[async_trait::async_trait]
impl ComponentService for DisposalScheduleComponentService {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        id: ComponentId,
        revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, ComponentMetadata), WorkerExecutorError> {
        let metadata = self.inner.get_metadata(id, Some(revision)).await?;
        if metadata.component_name.0 != "gc-disposal-provider" {
            return self.inner.get(engine, id, revision).await;
        }
        let marker = b"tool-gc-schedule-marker:0";
        let mut bytes = self.bytes.as_ref().clone();
        let positions = bytes
            .windows(marker.len())
            .enumerate()
            .filter_map(|(index, window)| (window == marker).then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(
            positions.len(),
            1,
            "the fixture must retain exactly one schedule data marker"
        );
        bytes[positions[0] + marker.len() - 1] = b'0' + self.schedule.load(Ordering::SeqCst) as u8;
        let component = wasmtime::component::Component::new(engine, bytes)
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        Ok((component, metadata))
    }

    async fn get_metadata(
        &self,
        id: ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<ComponentMetadata, WorkerExecutorError> {
        self.inner.get_metadata(id, revision).await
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

/// The tool of `tools` whose root command is `root_name`.
pub(super) fn provider_tool<'a>(tools: &'a [Tool], root_name: &str) -> Option<&'a Tool> {
    tools.iter().find(|tool| {
        tool.commands
            .nodes
            .first()
            .is_some_and(|root| root.name == root_name)
    })
}

/// The input of `command` of `definition`, on the command's canonical input record schema.
/// `values` name the fields; the names match when they are equal without `-`, `_` and case.
/// Fails when a field has no value or a value names no field.
pub(super) fn canonical_command_input(
    definition: &Tool,
    command: &str,
    values: Vec<(&str, SchemaValue)>,
) -> anyhow::Result<TypedSchemaValue> {
    let command_index = definition
        .command_index_by_path(&[command.to_string()])
        .ok_or_else(|| anyhow::anyhow!("the tool has no `{command}` command"))?;
    let schema = definition.canonical_input_record_schema(command_index)?;
    let SchemaType::Record { fields, .. } = &schema.root else {
        anyhow::bail!("the `{command}` input is not a record");
    };
    let normalize = |name: &str| name.replace(['-', '_'], "").to_lowercase();
    let mut values = values
        .into_iter()
        .map(|(name, value)| (normalize(name), value))
        .collect::<BTreeMap<_, _>>();
    let mut ordered = Vec::with_capacity(fields.len());
    for field in fields {
        ordered.push(
            values.remove(&normalize(&field.name)).ok_or_else(|| {
                anyhow::anyhow!("no value for `{command}` field `{}`", field.name)
            })?,
        );
    }
    anyhow::ensure!(
        values.is_empty(),
        "unused `{command}` inputs: {:?}",
        values.keys().collect::<Vec<_>>()
    );
    Ok(TypedSchemaValue::new(
        schema,
        SchemaValue::Record { fields: ordered },
    ))
}

/// The principal text of the agent `worker_id` of `agent_type` as the immediate caller of a
/// tool.
pub(super) async fn agent_caller_text(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    agent_type: &AgentTypeName,
    environment_id: EnvironmentId,
) -> anyhow::Result<String> {
    let fingerprint = executor.get_worker_metadata(worker_id).await?.fingerprint;
    Ok(callers::principal_text(
        &callers::agent_in(
            worker_id.agent_id,
            agent_type.clone(),
            fingerprint,
            environment_id,
        )
        .immediate,
    ))
}

/// The tool result contracts in the oplog of an agent.
pub(super) struct ResultContracts {
    /// The declared result schema of each `ToolResultContract` entry.
    pub(super) schemas: BTreeMap<OplogIndex, Option<SchemaGraph>>,
    /// The contract that each `End` with a tool result names, in oplog order.
    pub(super) named_by_ends: Vec<OplogIndex>,
}

pub(super) async fn result_contracts(
    executor: &TestWorkerExecutor,
    agent_id: &AgentId,
) -> anyhow::Result<ResultContracts> {
    executor.commit_oplog(agent_id).await?;
    let mut contracts = ResultContracts {
        schemas: BTreeMap::new(),
        named_by_ends: Vec::new(),
    };
    for (offset, entry) in executor
        .stored_oplog(agent_id)
        .await
        .into_iter()
        .enumerate()
    {
        match entry {
            OplogEntry::ToolResultContract { contract, .. } => {
                let contract = executor.stored_payload(agent_id, contract).await?;
                contracts
                    .schemas
                    .insert(OplogIndex::from_u64(offset as u64 + 1), contract.result);
            }
            OplogEntry::End {
                tool_contract: Some(contract),
                ..
            } => contracts.named_by_ends.push(contract),
            _ => {}
        }
    }
    Ok(contracts)
}

/// The parent that a call from the last `method` invocation that `history` starts on `agent`
/// names: that invocation.
pub(super) fn started_method_as_parent(
    history: &[PublicOplogEntryWithIndex],
    agent: &AgentId,
    method: &str,
) -> golem_common::model::oplog::PublicParentInvocation {
    let invocation_id = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(
                    invocation,
                ) if invocation.method_name == method => Some(invocation.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .next_back()
        .unwrap_or_else(|| panic!("{agent} started {method}"));
    golem_common::model::oplog::PublicParentInvocation::Invocation(
        golem_common::model::oplog::PublicParentInvocationId {
            invocation_id: format!("{agent}.{invocation_id}"),
        },
    )
}

/// The parents that the pending entry and the start of the external tool invocation `id` record.
pub(super) fn tool_invocation_parents(
    history: &[PublicOplogEntryWithIndex],
    id: InvocationId,
) -> Vec<Option<golem_common::model::oplog::PublicParentInvocation>> {
    history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(pending) => Some(&pending.invocation),
            PublicOplogEntry::AgentInvocationStarted(started) => Some(&started.invocation),
            _ => None,
        })
        .filter_map(|invocation| match invocation {
            golem_common::model::oplog::PublicAgentInvocation::ExternalTool(tool)
                if tool.invocation_id == id =>
            {
                Some(tool.parent_invocation.clone())
            }
            _ => None,
        })
        .collect()
}
