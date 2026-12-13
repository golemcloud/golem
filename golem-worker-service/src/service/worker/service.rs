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

use super::WorkerResult;
use super::{
    ConnectWorkerStream, FoundAgents, InvocationRequestStream, InvocationResponseStream,
    OplogRangeRead, WorkerClient, WorkerServiceError,
};
use crate::api::agents::{
    AgentInvocationMode, AgentInvocationRequest, AgentInvocationResult, AgentKeyRequest,
    AgentReference, CreateAgentRequest, NativeToolDefinition, NativeToolDescribeRequest,
    NativeToolFailure, NativeToolInvocationMode, NativeToolInvocationRequest,
    NativeToolInvocationResponse, NativeToolResult, NativeToolSuccess,
};
use crate::invocation_session_token::{
    SessionAgentIdentity, SessionInvocationTarget, SessionTokenPayload,
};
use crate::service::agent_resolution_cache::AgentResolutionCache;
use crate::service::agent_types::AgentTypeResolver;
use crate::service::auth::{AuthService, AuthServiceError};
use crate::service::component::ComponentService;
use crate::service::limit::LimitService;
use crate::service::worker::RoutedTarget;
use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::invocation_request;
use golem_api_grpc::proto::golem::worker::{
    ExternalToolInvocation, InvocationContext, InvocationRequest, InvocationStart, ResumeAttach,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    CreateStreamSessionRequest, CreateStreamSessionSuccess, DurableStreamAttachmentControlRequest,
    ExportStreamControlResult, ReadStreamSlotRequest, ReadStreamSlotSuccess,
};
use golem_common::SafeDisplay;
use golem_common::base_model::json::NormalizedJsonValue;
use golem_common::base_model::path::escape_file_path;
use golem_common::model::AgentInvocationOutput;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::AgentUpdateMode;
use golem_common::model::agent::RegisteredAgentType;
use golem_common::model::agent::{
    AgentConfigSource, AgentMode, AgentTypeName, InvocationFreshnessDisposition, OwnerKind,
    ParsedAgentKey,
};
use golem_common::model::agent::{
    AgentMetadataDto, AgentTarget, ResolvedRevert, RevertWorkerTarget,
};
use golem_common::model::application::ApplicationName;
use golem_common::model::authority::{
    AgentTarget as DecisionAgentTarget, AgentVerb as DecisionAgentVerb, AuthorizationRequest,
    CatalogOperation, DesignatedKind, EntityIdText, EnvironmentTarget, Grantors,
    InvocationOwner as DecisionInvocationOwner, InvocationTarget, Operation, OperationPart,
    OperationShapeError, PromiseOwner, PromiseTarget, Resource, Target as DecisionTarget,
    ToolTarget, ToolVerb as DecisionToolVerb,
};
use golem_common::model::caller::{Caller, ClaimVisibility};
use golem_common::model::card::owner::{AgentOwnerLeafPattern, AgentOwnerPattern};
use golem_common::model::card::{
    AgentInvocationIdPattern, AgentMethodName, AgentPluginName, AgentResourcePattern, AgentVerb,
    CardId, ClassPermissionTarget, FilesystemPathPattern, FilesystemResourcePattern,
    FilesystemVerb, OplogResourcePattern, OplogVerb, PartChecks, PermissionTarget, StoredCard,
    exec_check,
};
use golem_common::model::component::{
    CanonicalFilePath, ComponentId, ComponentRevision, PluginPriority,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::entity::EnvOverlay;
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::filesystem::{
    FileByteSelection, FileReadError, FileReadHead, FileReadMode, FileReadSource,
    unescape_file_read_path, validate_file_read_path,
};
use golem_common::model::golem_issuer::GolemIssuer;
use golem_common::model::invocation_session_public::validate_env_overlay;
use golem_common::model::invocation_session_public::{
    InvocationSelector, JsonMethodInput, PublicAgentTarget, PublicConfigEntry, PublicErrorCode,
    PublicNativeToolTarget, PublicTypedValue,
};
use golem_common::model::oplog::OplogCursor;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntryWithIndex};
use golem_common::model::tool::{ToolBindingOwner, ToolName};
use golem_common::model::type_id::TypeId;
use golem_common::model::{
    AgentFilter, AgentFingerprint, AgentId, IdempotencyKey, IdempotencyScope, InvocationId,
    InvocationRequestKey, OwnedAgentId, OwnedInvocationId, PageScanRequest, PromiseId, ScanCursor,
    StandaloneToolInvocation,
};
use golem_common::schema::ExternalSchemaValue;
use golem_common::schema::agent::AgentConfigDeclarationSchema;
use golem_common::schema::json_input_schema_value_to_typed_schema_value;
use golem_common::schema::public_json::{
    PublicSchemaValueError, PublicStreamReference, PublicStreamReferencePolicy,
    decode_public_schema_value as decode_public_json_schema_value,
};
use golem_common::schema::stream::SchemaValueStream;
use golem_common::schema::{
    FieldSource, InputSchema, NamedFieldType, ResultValuePayload, SchemaGraph, SchemaType,
    SchemaValue, TypedSchemaValue, UnionValuePayload, VariantValuePayload,
};
use golem_service_base::clients::registry::RegistryServiceError;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::audit::DecisionAudit;
use golem_service_base::model::auth::denial::UnknownId;
use golem_service_base::model::auth::surface::Surface;
use golem_service_base::model::auth::{
    AuthCtx, AuthorizationError, Authorizer, CompatibilityAuthorizer, decide_with_todays_checks,
};
use golem_service_base::model::component::Component;
use golem_service_base::model::{
    AgentLogPage, ComponentFileSystemNode, FileReadResponse, GetOplogResponse,
};
use std::pin::Pin;
use std::{collections::HashMap, sync::Arc};

fn public_input_graph(graph: &SchemaGraph, input_schema: &InputSchema) -> SchemaGraph {
    let fields = input_schema
        .fields()
        .iter()
        .filter(|field| matches!(field.source, FieldSource::UserSupplied))
        .map(|field| NamedFieldType {
            name: field.name.clone(),
            body: field.schema.clone(),
            metadata: field.metadata.clone(),
        })
        .collect();
    SchemaGraph {
        defs: graph.defs.clone(),
        root: SchemaType::record(fields),
    }
}

fn decode_public_agent_config(
    graph: &SchemaGraph,
    declarations: &[AgentConfigDeclarationSchema],
    entries: Vec<PublicConfigEntry>,
) -> Result<Vec<AgentConfigEntryDto>, PublicSchemaValueError> {
    entries
        .into_iter()
        .map(|entry| {
            let declaration = declarations
                .iter()
                .find(|declaration| {
                    declaration.source == AgentConfigSource::Local && declaration.path == entry.path
                })
                .ok_or_else(|| {
                    PublicSchemaValueError::new(
                        PublicErrorCode::ValidationError,
                        format!(
                            "agent type does not declare local config {}",
                            entry.path.join(".")
                        ),
                    )
                })?;
            let value = golem_common::schema::render::from_json_value(
                graph,
                &declaration.value_type,
                &entry.value,
            )
            .map_err(|error| {
                PublicSchemaValueError::new(
                    PublicErrorCode::ValidationError,
                    format!(
                        "config value for path {} does not match its schema: {error}",
                        entry.path.join(".")
                    ),
                )
            })?;
            let value =
                golem_schema::schema::render::to_json_value(graph, &declaration.value_type, &value)
                    .map_err(|error| {
                        PublicSchemaValueError::new(
                            PublicErrorCode::ValidationError,
                            format!(
                                "config value for path {} cannot be encoded canonically: {error}",
                                entry.path.join(".")
                            ),
                        )
                    })?;
            Ok(AgentConfigEntryDto {
                path: entry.path,
                value: NormalizedJsonValue::new(value),
            })
        })
        .collect()
}

/// Checks a trusted resume request built from a public session against the invocation session
/// protocol before it is dispatched, so a malformed request produced by the public adapter
/// fails here with its protocol error instead of reaching the executor.
fn validate_trusted_resume_request(request: &InvocationRequest) -> Result<(), WorkerServiceError> {
    InvocationSessionState::default()
        .validate_trusted_request(request)
        .map_err(|error| {
            WorkerServiceError::Internal(format!(
                "public resume produced an invalid trusted request: {error}"
            ))
        })
}

pub(crate) fn decode_public_session_schema_value(
    value: golem_schema::proto::golem::schema::SchemaValue,
) -> Result<SchemaValue, String> {
    decode_public_schema_value(value, true)
}

fn decode_public_schema_value(
    value: golem_schema::proto::golem::schema::SchemaValue,
    allow_stream_references: bool,
) -> Result<SchemaValue, String> {
    use golem_schema::proto::golem::schema::{result_value, schema_value};

    let value = value
        .value
        .ok_or_else(|| "Missing field: SchemaValue.value".to_string())?;
    match value {
        schema_value::Value::RecordValue(record) => Ok(SchemaValue::Record {
            fields: record
                .fields
                .into_iter()
                .map(|value| decode_public_schema_value(value, allow_stream_references))
                .collect::<Result<_, _>>()?,
        }),
        schema_value::Value::VariantValue(variant) => {
            Ok(SchemaValue::Variant(VariantValuePayload {
                case: variant.case,
                payload: variant
                    .payload
                    .map(|payload| {
                        decode_public_schema_value(*payload, allow_stream_references).map(Box::new)
                    })
                    .transpose()?,
            }))
        }
        schema_value::Value::TupleValue(tuple) => Ok(SchemaValue::Tuple {
            elements: tuple
                .elements
                .into_iter()
                .map(|value| decode_public_schema_value(value, allow_stream_references))
                .collect::<Result<_, _>>()?,
        }),
        schema_value::Value::ListValue(list) => Ok(SchemaValue::List {
            elements: list
                .elements
                .into_iter()
                .map(|value| decode_public_schema_value(value, allow_stream_references))
                .collect::<Result<_, _>>()?,
        }),
        schema_value::Value::FixedListValue(list) => Ok(SchemaValue::FixedList {
            elements: list
                .elements
                .into_iter()
                .map(|value| decode_public_schema_value(value, allow_stream_references))
                .collect::<Result<_, _>>()?,
        }),
        schema_value::Value::MapValue(map) => Ok(SchemaValue::Map {
            entries: map
                .entries
                .into_iter()
                .map(|entry| {
                    let key = entry
                        .key
                        .ok_or_else(|| "Missing field: MapEntry.key".to_string())?;
                    let value = entry
                        .value
                        .ok_or_else(|| "Missing field: MapEntry.value".to_string())?;
                    Ok((
                        decode_public_schema_value(key, allow_stream_references)?,
                        decode_public_schema_value(value, allow_stream_references)?,
                    ))
                })
                .collect::<Result<_, String>>()?,
        }),
        schema_value::Value::OptionValue(option) => Ok(SchemaValue::Option {
            inner: option
                .inner
                .map(|inner| {
                    decode_public_schema_value(*inner, allow_stream_references).map(Box::new)
                })
                .transpose()?,
        }),
        schema_value::Value::ResultValue(result) => match result.result {
            Some(result_value::Result::Ok(value)) => {
                Ok(SchemaValue::Result(ResultValuePayload::Ok {
                    value: Some(Box::new(decode_public_schema_value(
                        *value,
                        allow_stream_references,
                    )?)),
                }))
            }
            Some(result_value::Result::OkUnit(_)) => {
                Ok(SchemaValue::Result(ResultValuePayload::Ok { value: None }))
            }
            Some(result_value::Result::Err(value)) => {
                Ok(SchemaValue::Result(ResultValuePayload::Err {
                    value: Some(Box::new(decode_public_schema_value(
                        *value,
                        allow_stream_references,
                    )?)),
                }))
            }
            Some(result_value::Result::ErrUnit(_)) => {
                Ok(SchemaValue::Result(ResultValuePayload::Err { value: None }))
            }
            None => Err("Missing field: ResultValue.result".to_string()),
        },
        schema_value::Value::UnionValue(union) => {
            let body = union
                .body
                .ok_or_else(|| "Missing field: UnionValue.body".to_string())?;
            Ok(SchemaValue::Union(UnionValuePayload {
                tag: union.tag,
                body: Box::new(decode_public_schema_value(*body, allow_stream_references)?),
            }))
        }
        schema_value::Value::SecretValue(_) | schema_value::Value::QuotaTokenValue(_) => {
            Err("host-managed capability values cannot cross the public boundary".to_string())
        }
        schema_value::Value::StreamReference(reference) if allow_stream_references => Ok(
            SchemaValue::Stream(SchemaValueStream::from_host_endpoint(reference.stream_id)),
        ),
        schema_value::Value::StreamReference(reference) => Err(format!(
            "stream reference {} is not valid in constructor parameters",
            reference.stream_id
        )),
        value => golem_schema::proto::golem::schema::SchemaValue { value: Some(value) }.try_into(),
    }
}

fn start_environment_id(start: &InvocationStart) -> WorkerResult<EnvironmentId> {
    start
        .environment_id
        .ok_or_else(|| WorkerServiceError::TypeChecker("environment_id not found".to_string()))?
        .try_into()
        .map_err(WorkerServiceError::TypeChecker)
}

fn start_target(start: &InvocationStart) -> WorkerResult<AgentTarget> {
    start
        .target
        .clone()
        .ok_or_else(|| WorkerServiceError::TypeChecker("target not found".to_string()))?
        .try_into()
        .map_err(WorkerServiceError::TypeChecker)
}

fn proto_freshness_disposition(freshness_disposition: InvocationFreshnessDisposition) -> i32 {
    match freshness_disposition {
        InvocationFreshnessDisposition::MayExist => {
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32
        }
        InvocationFreshnessDisposition::KnownFresh => {
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32
        }
    }
}

fn parse_final_invocation_id(key: &str) -> WorkerResult<golem_common::model::InvocationId> {
    key.parse().map_err(|_| {
        WorkerExecutorError::invalid_request("Invalid invocation ID: expected a UUID").into()
    })
}

fn agent_verb_for_invocation_mode(mode: i32) -> AgentVerb {
    if mode == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32 {
        AgentVerb::View
    } else {
        AgentVerb::Invoke
    }
}

/// A permission that a request to an agent needs. Its owner is the agent's, which is known
/// only once the request knows the agent's component.
#[derive(Clone, Debug)]
pub(crate) enum AgentPermission {
    Agent(AgentVerb, AgentResourcePattern),
    Oplog(OplogResourcePattern),
    Filesystem(FilesystemVerb, FilesystemResourcePattern),
}

impl AgentPermission {
    fn filesystem(verb: FilesystemVerb, path: &CanonicalFilePath) -> WorkerResult<Self> {
        let resource = FilesystemPathPattern::parse(path.as_abs_str())
            .map(FilesystemResourcePattern::Path)
            .map_err(WorkerServiceError::TypeChecker)?;
        Ok(Self::Filesystem(verb, resource))
    }

    fn target(&self, owner: AgentOwnerPattern) -> PermissionTarget {
        match self {
            Self::Agent(verb, resource) => PermissionTarget::Agent(ClassPermissionTarget {
                owner,
                verb: Some(*verb),
                resource: resource.clone(),
            }),
            Self::Oplog(resource) => PermissionTarget::Oplog(ClassPermissionTarget {
                owner,
                verb: Some(OplogVerb::Read),
                resource: resource.clone(),
            }),
            Self::Filesystem(verb, resource) => {
                PermissionTarget::Filesystem(ClassPermissionTarget {
                    owner,
                    verb: Some(*verb),
                    resource: resource.clone(),
                })
            }
        }
    }
}

/// The owner of an agent of `component`. `agent_type` is the trusted name of the agent's
/// type, from its Create entry or from the request that creates it.
pub(crate) fn agent_owner(
    component: &Component,
    agent_id: AgentId,
    agent_type: Option<AgentTypeName>,
) -> AgentOwnerPattern {
    AgentOwnerPattern::Agent {
        account: component.account_email.clone(),
        application: component.application_name.clone(),
        environment: component.environment_name.clone(),
        component: component.component_name.clone(),
        agent: AgentOwnerLeafPattern::agent(agent_id, agent_type),
    }
}

/// Today's check for a request to every agent of a type, such as a listing.
fn agent_type_check(component: &Component, agent_type: &AgentTypeName) -> PermissionTarget {
    PermissionTarget::Agent(ClassPermissionTarget {
        owner: AgentOwnerPattern::Agent {
            account: component.account_email.clone(),
            application: component.application_name.clone(),
            environment: component.environment_name.clone(),
            component: component.component_name.clone(),
            agent: AgentOwnerLeafPattern::AgentTypeWildcard(agent_type.clone()),
        },
        verb: Some(AgentVerb::View),
        resource: AgentResourcePattern::Empty,
    })
}

/// The decision's operation for listing the agents of `component`'s environment.
fn list_agents(component: &Component) -> WorkerResult<Operation> {
    Operation::single(
        CatalogOperation::ListAgents,
        Resource::None,
        DecisionTarget::Environment(EnvironmentTarget {
            account_id: component.account_id,
            application_id: component.application_id,
            environment_id: component.environment_id,
        }),
    )
    .map_err(|error| WorkerServiceError::Internal(error.to_string()))
}

/// Today's check of a request to every agent of a component, such as describing its baseline
/// tools.
fn component_agents_check(
    component: &Component,
    verb: AgentVerb,
    resource: AgentResourcePattern,
) -> PermissionTarget {
    PermissionTarget::Agent(ClassPermissionTarget {
        owner: AgentOwnerPattern::ComponentAgents {
            account: component.account_email.clone(),
            application: component.application_name.clone(),
            environment: component.environment_name.clone(),
            component: component.component_name.clone(),
        },
        verb: Some(verb),
        resource,
    })
}

/// Where a management request comes from. Every caller states it; there is no default.
#[derive(Clone, Debug)]
pub enum RequestOrigin {
    /// An entry point: REST, or a service that acts for itself.
    EntryPoint,
    /// A typed internal call made for an invocation, such as a command of the `golem` tool: the
    /// caller chain and the attributed invocation, both from the executor's attribution, never
    /// from a field that the client sets.
    Invocation {
        caller: Box<Caller>,
        invocation: InvocationTarget,
    },
}

/// An agent operation as the decision request names it, with the card checks that today's code
/// makes for it on the agent.
#[derive(Clone, Debug)]
pub(crate) struct AgentAccess {
    operation: CatalogOperation,
    resource: Resource,
    /// The part of the operation that is not the agent: the agent's promise, its invocation, or
    /// the tool of a hosted exec.
    other: AccessTarget,
    permissions: Vec<AgentPermission>,
    /// The caller that the request names, such as the calling agent of a fork or an update that
    /// an agent asks for. Without it, the decision names the account of the request's token.
    caller: Option<Caller>,
    /// The invocation that the request is attributed to, for a typed internal call made for an
    /// invocation.
    invocation: Option<InvocationTarget>,
}

#[derive(Clone, Debug)]
enum AccessTarget {
    Agent,
    Promise(PromiseId),
    /// An invocation. `owner` is its owner as the request names it, which the answer of an unknown
    /// invocation names; without one, the invocation is the agent's own.
    Invocation {
        id: InvocationId,
        owner: Option<golem_common::model::InvocationOwner>,
    },
    /// The tool part of a hosted exec. It has no card check today.
    HostedExec {
        tool: ToolName,
        command: String,
    },
    /// The tool part of the description of a tool bound to the agent. It has no card check
    /// today.
    HostedTool(ToolName),
    /// No decision yet; see `AgentAccess::unclassified`.
    Unclassified,
}

impl AgentAccess {
    pub(crate) fn new(
        operation: CatalogOperation,
        resource: Resource,
        permissions: impl IntoIterator<Item = AgentPermission>,
    ) -> Self {
        Self {
            operation,
            resource,
            other: AccessTarget::Agent,
            permissions: permissions.into_iter().collect(),
            caller: None,
            invocation: None,
        }
    }

    /// The same access, decided for `caller` when the request names one.
    fn called_by(self, caller: Option<Caller>) -> Self {
        Self { caller, ..self }
    }

    /// The caller that the decision of this access names: the caller that the request names,
    /// else the acting account of `auth`. A control records it as its requester.
    fn requester(&self, auth: &AuthCtx, issuer: &str) -> Caller {
        self.caller
            .clone()
            .unwrap_or_else(|| auth.acting_caller(issuer))
    }

    /// The same access, made from `origin`: for an invocation, decided for its caller and
    /// attributed to it.
    fn with_origin(self, origin: &RequestOrigin) -> Self {
        match origin {
            RequestOrigin::EntryPoint => self,
            RequestOrigin::Invocation { caller, invocation } => Self {
                caller: Some(caller.as_ref().clone()),
                invocation: Some(invocation.clone()),
                ..self
            },
        }
    }

    /// The decision request of `operation`: the caller that the request names asks on its own
    /// authority, else `entry` gives the request of the account of the request's token. It names
    /// the invocation that the request is attributed to, if any.
    fn decision_request(
        &self,
        operation: Operation,
        entry: impl FnOnce(Operation) -> AuthorizationRequest,
    ) -> AuthorizationRequest {
        let request = match &self.caller {
            Some(caller) => AuthorizationRequest::new(caller.clone(), operation),
            None => entry(operation),
        };
        match &self.invocation {
            Some(invocation) => request.with_invocation(invocation.clone()),
            None => request,
        }
    }

    fn tool_invocation_method_name(&self) -> WorkerResult<Option<&str>> {
        match self.permissions.as_slice() {
            [AgentPermission::Agent(AgentVerb::Invoke, AgentResourcePattern::Any)] => Ok(None),
            [AgentPermission::Agent(AgentVerb::Invoke, AgentResourcePattern::Method(name))] => {
                Ok(Some(&name.0))
            }
            _ => Err(WorkerServiceError::Internal(
                "fresh tool invocation requires invocation access".into(),
            )),
        }
    }

    /// A creation of the agent, which a caller that may invoke `resource` on it may make.
    fn create_agent(resource: AgentResourcePattern) -> Self {
        Self::new(
            CatalogOperation::CreateAgent,
            Resource::None,
            [AgentPermission::Agent(AgentVerb::Invoke, resource)],
        )
    }

    /// A methodless upsert: `invoke` on any one method of the selected agent, or of the keyed
    /// agent if it does not exist yet. Today's check is `invoke : *`.
    fn upsert_agent() -> Self {
        Self::new(
            CatalogOperation::UpsertAgent,
            Resource::AnyOneMethod,
            [AgentPermission::Agent(
                AgentVerb::Invoke,
                AgentResourcePattern::Any,
            )],
        )
    }

    /// A lookup of an invocation's result: `read-invocation` on the invocation that `key` names,
    /// with today's `view` check. A key that is not an invocation ID names no invocation, so the
    /// lookup keeps today's view of the agent, and the executor refuses the key as today.
    fn lookup(key: Option<&str>, permission: AgentPermission) -> Self {
        match key.and_then(|key| key.parse::<golem_common::model::InvocationId>().ok()) {
            Some(invocation_id) => {
                Self::on_invocation(CatalogOperation::ReadInvocation, invocation_id, permission)
            }
            None => Self::new(CatalogOperation::ViewAgent, Resource::None, [permission]),
        }
    }

    /// Whether this access looks up an invocation's result.
    fn is_lookup(&self) -> bool {
        matches!(
            self.operation,
            CatalogOperation::ReadInvocation | CatalogOperation::ViewAgent
        )
    }

    /// A fork of the agent, decided for the caller that the request names.
    fn fork(caller: Option<Caller>) -> Self {
        Self::agent(
            CatalogOperation::ForkAgent,
            AgentVerb::Fork,
            AgentResourcePattern::Empty,
        )
        .called_by(caller)
    }

    /// An update of the agent's revision, decided for the requester that the request names.
    fn update_revision(requester: Option<Caller>) -> Self {
        Self::agent(
            CatalogOperation::UpdateAgentRevision,
            AgentVerb::UpdateRevision,
            AgentResourcePattern::Empty,
        )
        .called_by(requester)
    }

    /// An invocation in `mode`: a lookup reads the invocation that its key `key` names, a method
    /// call invokes the agent, and a start without a method creates it.
    fn invocation(mode: i32, method_name: Option<&String>, key: Option<&str>) -> Self {
        let verb = agent_verb_for_invocation_mode(mode);
        let resource = method_name
            .map(|method_name| AgentResourcePattern::Method(AgentMethodName(method_name.clone())))
            .unwrap_or(AgentResourcePattern::Any);
        let permission = AgentPermission::Agent(verb, resource);
        match (verb, method_name) {
            (AgentVerb::View, _) => Self::lookup(key, permission),
            (_, Some(method_name)) => Self::new(
                CatalogOperation::InvokeAgent,
                Resource::Method(method_name.clone()),
                [permission],
            ),
            (_, None) => Self::new(CatalogOperation::CreateAgent, Resource::None, [permission]),
        }
    }

    fn agent(operation: CatalogOperation, verb: AgentVerb, resource: AgentResourcePattern) -> Self {
        Self::new(
            operation,
            Resource::None,
            [AgentPermission::Agent(verb, resource)],
        )
    }

    /// A call of `method_name`.
    fn invoke(method_name: &str) -> Self {
        Self::new(
            CatalogOperation::InvokeAgent,
            Resource::Method(method_name.to_string()),
            [AgentPermission::Agent(
                AgentVerb::Invoke,
                AgentResourcePattern::Method(AgentMethodName(method_name.to_string())),
            )],
        )
    }

    fn promise(promise_id: PromiseId, permission: AgentPermission) -> Self {
        Self {
            other: AccessTarget::Promise(promise_id),
            ..Self::new(
                CatalogOperation::SendToPromise,
                Resource::None,
                [permission],
            )
        }
    }

    /// An operation on one invocation of the agent.
    fn on_invocation(
        operation: CatalogOperation,
        invocation_id: InvocationId,
        permission: AgentPermission,
    ) -> Self {
        Self {
            other: AccessTarget::Invocation {
                id: invocation_id,
                owner: None,
            },
            ..Self::new(operation, Resource::None, [permission])
        }
    }

    /// An operation on an invocation that the request names with its owner, as the invocation
    /// API does: the agent, or the tool of a standalone invocation.
    fn on_named_invocation(
        operation: CatalogOperation,
        invocation: &OwnedInvocationId,
        permission: AgentPermission,
    ) -> Self {
        Self {
            other: AccessTarget::Invocation {
                id: invocation.id(),
                owner: Some(invocation.owner().clone()),
            },
            ..Self::new(operation, Resource::None, [permission])
        }
    }

    /// An access whose operation is named later: the session and Durable Streams protocols, and
    /// the checks that refuse an ID that is not an agent address. It keeps today's checks, outside
    /// `decide`.
    fn unclassified(permissions: impl IntoIterator<Item = AgentPermission>) -> Self {
        Self {
            other: AccessTarget::Unclassified,
            ..Self::new(CatalogOperation::ViewAgent, Resource::None, permissions)
        }
    }

    /// A hosted exec: `agent : exec` on the agent, which today's `invoke : *` answers, and
    /// `tool : invoke`, which today's REST path does not check.
    fn hosted_exec(tool: ToolName, command: String) -> Self {
        Self {
            other: AccessTarget::HostedExec { tool, command },
            ..Self::agent(
                CatalogOperation::HostedExec,
                AgentVerb::Invoke,
                AgentResourcePattern::Any,
            )
        }
    }

    /// The description of a tool bound to the agent: `agent : view` on the agent, which today's
    /// `view : *` answers, and `tool : view`, which today's REST path does not check.
    fn hosted_tool(tool: ToolName) -> Self {
        Self {
            other: AccessTarget::HostedTool(tool),
            ..Self::agent(
                CatalogOperation::ViewHostedTool,
                AgentVerb::View,
                AgentResourcePattern::Any,
            )
        }
    }

    /// The error of a denial of this access on `agent_id`. Its target is the target that the
    /// request names, so that REST answers as for a missing target of that kind: a promise, an
    /// invocation, or else the agent (5.3 Rule 21, D27).
    fn denied(&self, agent_id: AgentId) -> WorkerServiceError {
        let target = match &self.other {
            AccessTarget::Promise(promise_id) => {
                UnknownId::new(DesignatedKind::Promise, promise_id)
            }
            AccessTarget::Invocation { id, owner } => UnknownId::new(
                DesignatedKind::Invocation,
                OwnedInvocationId::new(owner.clone().unwrap_or_else(|| agent_id.into()), *id),
            ),
            AccessTarget::Agent
            | AccessTarget::HostedExec { .. }
            | AccessTarget::HostedTool(_)
            | AccessTarget::Unclassified => UnknownId::new(DesignatedKind::Agent, agent_id),
        };
        WorkerServiceError::AgentAccessDenied { agent_id, target }
    }

    /// The decision's operation on `agent`, and today's checks for each of its parts.
    fn decision(
        &self,
        agent: DecisionAgentTarget,
        owner: &AgentOwnerPattern,
    ) -> Result<(Operation, Vec<PartChecks>), OperationShapeError> {
        let checks = self
            .permissions
            .iter()
            .map(|permission| permission.target(owner.clone()))
            .collect::<Vec<_>>();
        match &self.other {
            AccessTarget::Agent | AccessTarget::Unclassified => Ok((
                Operation::single(
                    self.operation,
                    self.resource.clone(),
                    DecisionTarget::Agent(agent),
                )?,
                vec![checks.into()],
            )),
            AccessTarget::Promise(promise_id) => Ok((
                Operation::single(
                    self.operation,
                    self.resource.clone(),
                    DecisionTarget::Promise(PromiseTarget {
                        id: EntityIdText(promise_id.to_string()),
                        owner: PromiseOwner::Agent(agent),
                    }),
                )?,
                vec![checks.into()],
            )),
            AccessTarget::Invocation { id, .. } => Ok((
                Operation::single(
                    self.operation,
                    self.resource.clone(),
                    DecisionTarget::Invocation(InvocationTarget {
                        invocation_id: *id,
                        owner: DecisionInvocationOwner::Agent(agent),
                    }),
                )?,
                vec![checks.into()],
            )),
            AccessTarget::HostedExec { tool, command } => {
                let tool = ToolTarget {
                    environment_id: agent.environment_id,
                    tool_name: tool.clone(),
                };
                Ok((
                    Operation::hosted_exec(agent, tool, command.clone())?,
                    vec![
                        vec![exec_check(owner.clone())].into(),
                        PartChecks::NotCheckedToday,
                    ],
                ))
            }
            AccessTarget::HostedTool(tool) => {
                let tool = ToolTarget {
                    environment_id: agent.environment_id,
                    tool_name: tool.clone(),
                };
                Ok((
                    Operation::new(
                        CatalogOperation::ViewHostedTool,
                        vec![
                            OperationPart::new(
                                DecisionAgentVerb::View,
                                Resource::None,
                                DecisionTarget::Agent(agent),
                            ),
                            OperationPart::new(
                                DecisionToolVerb::View,
                                Resource::None,
                                DecisionTarget::Tool(tool),
                            ),
                        ],
                    )?,
                    vec![checks.into(), PartChecks::NotCheckedToday],
                ))
            }
        }
    }
}

/// The text of a request's key, which a lookup's final key holds as an invocation ID.
fn request_key_text(request_key: &InvocationRequestKey) -> Option<&str> {
    match request_key {
        InvocationRequestKey::External { key, .. }
        | InvocationRequestKey::Internal(key)
        | InvocationRequestKey::RouteSession { key, .. } => Some(key.value.as_str()),
        InvocationRequestKey::Unkeyed(_) => None,
    }
}

/// The access of a tool call on an existing agent: a lookup reads the invocation that its key
/// `key` names, and a call is a hosted exec on the agent. A tool name that is not valid keeps
/// today's check, so the answer and its order stay as today.
fn tool_access(
    lookup: bool,
    key: Option<&str>,
    verb: AgentVerb,
    tool_name: &str,
    command_path: &[String],
) -> AgentAccess {
    let permission = AgentPermission::Agent(verb, AgentResourcePattern::Any);
    if lookup {
        return AgentAccess::lookup(key, permission);
    }
    match ToolName::try_from(tool_name) {
        Ok(tool) => AgentAccess::hosted_exec(tool, command_path.join(" ")),
        Err(_) => AgentAccess::unclassified([permission]),
    }
}

/// The access of an invocation session's start. A tool start on an existing agent is a hosted
/// exec, as on the REST door; every other start is an invocation in its mode.
fn session_start_access(start: &InvocationStart) -> AgentAccess {
    let key = start.idempotency_key.as_ref().map(|key| key.value.as_str());
    match start.external_tool.as_ref() {
        Some(tool) if !tool.fresh_owner => tool_access(
            start.mode() == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup,
            key,
            agent_verb_for_invocation_mode(start.mode),
            &tool.tool_name,
            &tool.command_path,
        ),
        _ => AgentAccess::invocation(start.mode, start.method_name.as_ref(), key),
    }
}

/// An agent owner without an agent type has no decision target yet. Its requests keep the 1.6
/// card check, outside `decide`, and so write no audit record: the owner of a standalone tool call
/// until standalone tool invocations get a decision target of their own, and an oplog processor
/// until processor installations become a caller kind of their own.
fn authorize_typeless_owner_with_1_6_check(
    auth: &AuthCtx,
    owner: &AgentOwnerPattern,
    access: &AgentAccess,
) -> Result<(), AuthorizationError> {
    access
        .permissions
        .iter()
        .try_for_each(|permission| auth.authorize_permission(&permission.target(owner.clone())))
}

/// The agent that a decision is about, with its owner in today's card checks.
struct DecidedAgent<'a> {
    environment_id: EnvironmentId,
    agent_id: AgentId,
    /// `None` for an owner without an agent type: the owner of a standalone tool call, or an
    /// oplog processor.
    agent_type: Option<&'a AgentTypeName>,
    /// `None` when the request makes a new lifetime, or reaches the agent by its key without its
    /// metadata.
    fingerprint: Option<AgentFingerprint>,
    owner: AgentOwnerPattern,
}

fn is_agent_not_found(error: &WorkerServiceError) -> bool {
    matches!(
        error,
        WorkerServiceError::AgentNotFound(_)
            | WorkerServiceError::GolemError(WorkerExecutorError::AgentNotFound { .. })
    )
}

/// The agent that an internal caller, such as an HTTP route, selects beside its constructor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentBinding {
    /// The keyed agent of the constructor. An ephemeral invocation runs on an instance of its
    /// own.
    Constructor,
    /// A new durable agent without a key for each invocation. An ephemeral type behaves as
    /// with `Constructor`.
    Fresh,
    /// The agent that serves one Durable Streams session of a route.
    StreamSession {
        route_scope: String,
        session: String,
    },
    /// The existing agent with this ID. It is never created; a missing agent is not found.
    Id(AgentId),
}

/// The requester that a cancel gives to its effect. The worker service's own work, which asks
/// as `AuthCtx::System` and names no caller or invocation origin, such as the cleanup of an
/// unfinished HTTP session, gives none.
fn effect_requester(auth: &AuthCtx, named: bool, requester: Caller) -> Option<Caller> {
    (named || !matches!(auth, AuthCtx::System)).then_some(requester)
}

/// An existing agent that a request names by its ID, with the component of its Create entry.
pub struct ManagedAgent {
    pub agent_id: OwnedAgentId,
    pub component: Component,
    pub metadata: AgentMetadataDto,
    /// The index of the latest oplog entry other than an invocation settlement.
    pub state_oplog_index: OplogIndex,
    /// The caller that the decision on this agent named. A control records it as its requester.
    pub requester: Caller,
}

impl ManagedAgent {
    fn owner(&self) -> AgentOwnerPattern {
        agent_owner(
            &self.component,
            self.agent_id.agent_id,
            self.metadata.agent_type_name.clone(),
        )
    }

    /// The agent as a decision names it.
    fn decided(&self) -> DecidedAgent<'_> {
        DecidedAgent {
            environment_id: self.agent_id.environment_id,
            agent_id: self.agent_id.agent_id,
            agent_type: self.metadata.agent_type_name.as_ref(),
            fingerprint: Some(self.metadata.fingerprint),
            owner: self.owner(),
        }
    }

    fn routed(&self) -> RoutedTarget {
        RoutedTarget::existing(
            self.agent_id.agent_id,
            self.metadata.agent_type_name.clone(),
        )
    }
}

/// Why a request asks whether its caller may see the agents of a type.
#[derive(Clone, Copy, Debug)]
enum TypeQuestion {
    /// The request lists agents. The listing makes one decision of its own, whatever the number
    /// of registrations of the type, so it has one audit record, allowed or denied.
    Listing(Surface),
    /// A lookup before another operation, which decides and records itself. The lookup writes
    /// nothing; its caller records the refusal that answers the request, and only that one.
    Lookup(Surface),
}

pub struct WorkerService {
    component_service: Arc<dyn ComponentService>,
    _auth_service: Arc<dyn AuthService>,
    limit_service: Arc<dyn LimitService>,
    worker_client: Arc<dyn WorkerClient>,
    agent_resolution_cache: Arc<AgentResolutionCache>,
    agent_types: Arc<AgentTypeResolver>,
    golem_issuer: GolemIssuer,
    audit: DecisionAudit,
    /// The decision requests that this service made. Only its unit tests read them; production
    /// builds do not compile this field.
    #[cfg(test)]
    decisions: Arc<std::sync::Mutex<Vec<AuthorizationRequest>>>,
}

pub struct PublicAgentSessionStart {
    pub environment_id: EnvironmentId,
    pub selector: InvocationSelector,
    pub config: Vec<PublicConfigEntry>,
    pub idempotency_key: String,
    pub attempt_id: uuid::Uuid,
    pub method_parameters: JsonMethodInput,
}

pub struct PublicToolSessionStart {
    pub environment_id: EnvironmentId,
    pub application: String,
    pub environment: String,
    pub target: PublicNativeToolTarget,
    pub tool_name: String,
    pub command_path: Vec<String>,
    pub input: PublicTypedValue,
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
    pub idempotency_key: String,
    pub attempt_id: uuid::Uuid,
    pub expected_deployment_revision: Option<DeploymentRevision>,
    pub env_overlay: EnvOverlay,
}

pub struct StartedPublicAgentSession {
    pub responses: InvocationResponseStream,
    pub initial_request: InvocationRequest,
    pub standalone_tool: bool,
    pub schema: SchemaGraph,
    pub output_schema: Option<SchemaType>,
    pub agent_id: AgentId,
    pub component_id: ComponentId,
    pub application: ApplicationName,
    pub environment: EnvironmentName,
    pub target: SessionInvocationTarget,
    pub component_revision: ComponentRevision,
}

pub struct PublicAgentSessionResume {
    pub environment_id: EnvironmentId,
    pub identity: SessionAgentIdentity,
    pub session: SessionTokenPayload,
    pub attempt_id: uuid::Uuid,
    pub operation: golem_api_grpc::proto::golem::worker::ResumeOperation,
    pub cursors: Vec<golem_api_grpc::proto::golem::worker::StreamCursor>,
}

#[derive(Debug)]
pub enum PublicAgentSessionStartError {
    Protocol(PublicSchemaValueError),
    Worker(WorkerServiceError),
}

impl From<PublicSchemaValueError> for PublicAgentSessionStartError {
    fn from(value: PublicSchemaValueError) -> Self {
        Self::Protocol(value)
    }
}

impl From<WorkerServiceError> for PublicAgentSessionStartError {
    fn from(value: WorkerServiceError) -> Self {
        Self::Worker(value)
    }
}

impl WorkerService {
    pub fn new(
        component_service: Arc<dyn ComponentService>,
        auth_service: Arc<dyn AuthService>,
        limit_service: Arc<dyn LimitService>,
        worker_client: Arc<dyn WorkerClient>,
        agent_resolution_cache: Arc<AgentResolutionCache>,
        agent_types: Arc<AgentTypeResolver>,
        golem_issuer: GolemIssuer,
        audit: DecisionAudit,
    ) -> Self {
        Self {
            component_service,
            _auth_service: auth_service,
            limit_service,
            worker_client,
            agent_resolution_cache,
            agent_types,
            golem_issuer,
            audit,
            #[cfg(test)]
            decisions: Arc::default(),
        }
    }

    /// Whether the caller may list the agents of `agent_type`, which `component` implements, as
    /// today's type-wide `agent : view` check answers. It writes no record: a listing and a
    /// lookup ask it for each registration of the type, and record their own answer.
    async fn may_list_agent_type(
        &self,
        auth: &AuthCtx,
        component: &Component,
        agent_type: &AgentTypeName,
    ) -> WorkerResult<bool> {
        if auth.is_system() {
            return Ok(true);
        }
        let Ok(operation) = list_agents(component) else {
            return Ok(false);
        };
        let authorizer = CompatibilityAuthorizer::new(auth, Vec::new()).with_type_checks([(
            agent_type.clone(),
            vec![agent_type_check(component, agent_type)],
        )]);
        let request = self.entry_request(auth, operation);
        Ok(authorizer
            .scope(&request)
            .await
            .agent_types
            .contains(agent_type))
    }

    /// Decides the listing of the agents of `agent_type` in the components that implement it,
    /// with the type-wide check of each of them and its audit record. A listing makes this one
    /// decision, whatever the number of registrations of the type, so its record names every card
    /// that allows a registration that the listing scans.
    async fn decide_type_listing(
        &self,
        auth: &AuthCtx,
        components: &[&Component],
        agent_type: &AgentTypeName,
        surface: Surface,
    ) -> WorkerResult<bool> {
        let Some(Ok(operation)) = components.first().map(|component| list_agents(component)) else {
            return Ok(false);
        };
        let checks = components
            .iter()
            .map(|component| agent_type_check(component, agent_type))
            .collect::<Vec<_>>();
        match self
            .decide_with(
                &self.audit,
                auth,
                self.entry_request(auth, operation),
                vec![checks.into()],
                surface,
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(error @ AuthorizationError::AuditUnavailable(_)) => Err(error.into()),
            Err(_) => Ok(false),
        }
    }

    /// Records the refused lookup of `agent_type`, which `component` implements, when that
    /// refusal is the request's answer: the same type-wide check, decided with an audit that
    /// records denials only. A lost record does not change the answer.
    async fn record_type_refusal(
        &self,
        auth: &AuthCtx,
        component: &Component,
        agent_type: &AgentTypeName,
        surface: Surface,
    ) {
        let Ok(operation) = list_agents(component) else {
            return;
        };
        let _ = self
            .decide_with(
                &self.audit.denials_only(),
                auth,
                self.entry_request(auth, operation),
                vec![vec![agent_type_check(component, agent_type)].into()],
                surface,
            )
            .await;
    }

    /// The caller of a request that an account token authenticated: the account in both roles.
    pub fn rest_caller(&self, auth: &AuthCtx) -> Caller {
        auth.entry_caller(self.golem_issuer.to_string())
    }

    /// The decision request of `operation` for a request that an account token authenticated:
    /// the acting account asks, which under admin impersonation is the admin, on the authority of
    /// the access account.
    fn entry_request(&self, auth: &AuthCtx, operation: Operation) -> AuthorizationRequest {
        auth.entry_request(self.golem_issuer.to_string(), operation)
    }

    /// Decides `operation` of `access` from the card checks that the call site makes today, one
    /// list for each part, for the caller that the access names, else for the account of `auth`.
    /// A denial is the error that today's checks give. `AuthCtx::System` skips the decision, as
    /// today.
    async fn decide(
        &self,
        auth: &AuthCtx,
        access: &AgentAccess,
        operation: Operation,
        checks: Vec<PartChecks>,
        surface: Surface,
    ) -> Result<Grantors, AuthorizationError> {
        self.decide_with(
            &self.audit,
            auth,
            self.access_request(auth, access, operation),
            checks,
            surface,
        )
        .await
    }

    /// The decision request of `operation` of `access`: for the caller that the access names, else
    /// for the account of `auth`.
    fn access_request(
        &self,
        auth: &AuthCtx,
        access: &AgentAccess,
        operation: Operation,
    ) -> AuthorizationRequest {
        access.decision_request(operation, |operation| self.entry_request(auth, operation))
    }

    /// Decides `request` from today's checks, with the records written as `audit` says.
    async fn decide_with(
        &self,
        audit: &DecisionAudit,
        auth: &AuthCtx,
        request: AuthorizationRequest,
        checks: Vec<PartChecks>,
        surface: Surface,
    ) -> Result<Grantors, AuthorizationError> {
        #[cfg(test)]
        self.decisions.lock().unwrap().push(request.clone());
        decide_with_todays_checks(auth, request, checks, audit, surface).await
    }

    /// Decides `access` on one agent, with the records written as `audit` says. An owner without
    /// an agent type has no decision target, so it keeps today's checks.
    async fn decide_on_agent(
        &self,
        audit: &DecisionAudit,
        auth: &AuthCtx,
        agent: DecidedAgent<'_>,
        access: &AgentAccess,
        surface: Surface,
    ) -> Result<(), AuthorizationError> {
        let todays_checks = || {
            access.permissions.iter().try_for_each(|permission| {
                auth.authorize_permission(&permission.target(agent.owner.clone()))
            })
        };
        let Some(agent_type) = agent.agent_type else {
            return authorize_typeless_owner_with_1_6_check(auth, &agent.owner, access);
        };
        if matches!(access.other, AccessTarget::Unclassified) {
            return todays_checks();
        }
        let target = DecisionAgentTarget {
            environment_id: agent.environment_id,
            agent_type: agent_type.clone(),
            agent_id: agent.agent_id,
            fingerprint: agent.fingerprint,
        };
        match access.decision(target, &agent.owner) {
            Ok((operation, checks)) => self
                .decide_with(
                    audit,
                    auth,
                    self.access_request(auth, access, operation),
                    checks,
                    surface,
                )
                .await
                .map(|_| ()),
            Err(error) => {
                tracing::error!(
                    "Agent access {:?} has no valid decision request: {error}",
                    access.operation
                );
                todays_checks()
            }
        }
    }

    /// Decides `access` on an agent that a request names by its ID. A denial has the same text
    /// as the denial of a missing agent, and names the access's target.
    async fn authorize_managed(
        &self,
        agent: &ManagedAgent,
        auth_ctx: &AuthCtx,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<()> {
        self.authorize_managed_with(&self.audit, agent, auth_ctx, access, surface)
            .await
    }

    /// [`Self::authorize_managed`] with the audit that the caller chooses. A denial names the
    /// access's target; an audit record that cannot be written stays the retryable `503`.
    async fn authorize_managed_with(
        &self,
        audit: &DecisionAudit,
        agent: &ManagedAgent,
        auth_ctx: &AuthCtx,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<()> {
        self.decide_on_agent(audit, auth_ctx, agent.decided(), access, surface)
            .await
            .map_err(|error| error.hide_denial(|| access.denied(agent.agent_id.agent_id)))
    }

    /// Decides `access` on the agent of a request that names it by its key or creates it, against
    /// the component that implements its type.
    async fn authorize_routed(
        &self,
        auth_ctx: &AuthCtx,
        component: &Component,
        target: &RoutedTarget,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<()> {
        let agent = DecidedAgent {
            environment_id: component.environment_id,
            agent_id: target.agent_id,
            agent_type: target.agent_type.as_ref(),
            fingerprint: None,
            owner: agent_owner(component, target.agent_id, target.agent_type.clone()),
        };
        self.decide_on_agent(&self.audit, auth_ctx, agent, access, surface)
            .await
            .map_err(AuthServiceError::Unauthorized)?;
        Ok(())
    }

    /// Decides a standalone tool call that runs on a fresh owner agent: `tool : invoke` on the
    /// tool, which today's check on the fresh owner answers.
    #[allow(clippy::too_many_arguments)]
    async fn authorize_fresh_tool_owner(
        &self,
        auth_ctx: &AuthCtx,
        component: &Component,
        owner_agent: AgentId,
        tool_name: &str,
        command_path: &[String],
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<()> {
        if !access.is_lookup() {
            let (operation, checks) =
                golem_service_base::model::auth::tool_invocation::tool_invocation_authorization(
                    component,
                    owner_agent,
                    ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?,
                    command_path,
                    access.tool_invocation_method_name()?,
                )
                .map_err(WorkerServiceError::TypeChecker)?;
            self.decide(auth_ctx, access, operation, checks, surface)
                .await
                .map_err(AuthServiceError::Unauthorized)?;
            return Ok(());
        }
        let owner = agent_owner(component, owner_agent, None);
        let checks = access
            .permissions
            .iter()
            .map(|permission| permission.target(owner.clone()))
            .collect::<Vec<_>>();
        checks
            .iter()
            .try_for_each(|check| auth_ctx.authorize_permission(check))
            .map_err(AuthServiceError::Unauthorized)?;
        Ok(())
    }

    /// The caller scope of the idempotency keys of a request that an account token
    /// authenticated: the scope of [`Self::rest_caller`]. This service builds it from the
    /// verified authority of the request, never from a caller that the request carries. A
    /// system request has no account behind it, so it has no scope, and its keys never
    /// deduplicate.
    pub fn rest_idempotency_scope(&self, auth: &AuthCtx) -> Option<IdempotencyScope> {
        match auth {
            AuthCtx::System => None,
            _ => auth.idempotency_scope(&self.rest_caller(auth)),
        }
    }

    /// Reads the agent that a request names by its ID; this never creates the agent. When it
    /// is missing, a caller that `permissions` would allow on the type's current implementer
    /// gets not found, and every other caller gets the denial that an existing agent gives, so
    /// the answer never tells an unauthorized caller whether the agent exists. A caller that
    /// expects another incarnation gets not found, and, as for a missing agent, only a denial
    /// gets a record.
    async fn read_agent(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: &AuthCtx,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<ManagedAgent> {
        let (agent, _) = self
            .read_agent_with_access(
                agent_id,
                expected_fingerprint,
                auth_ctx,
                false,
                |_| access.clone(),
                surface,
            )
            .await?;
        Ok(agent)
    }

    async fn read_agent_with_access(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: &AuthCtx,
        include_retained_start: bool,
        access: impl FnOnce(Option<OplogIndex>) -> AgentAccess,
        surface: Surface,
    ) -> WorkerResult<(ManagedAgent, Option<OplogIndex>)> {
        match self
            .worker_client
            .get_metadata(
                &agent_id.agent_id,
                agent_id.environment_id,
                include_retained_start,
                auth_ctx.clone(),
            )
            .await
        {
            Ok(existing) => {
                let retained_start = existing.retained_start;
                if include_retained_start
                    && !retained_start.is_some_and(|start| start >= OplogIndex::INITIAL)
                {
                    return Err(WorkerServiceError::Internal(
                        "Missing or invalid retained start in agent metadata".to_string(),
                    ));
                }
                let component = self
                    .component_service
                    .get_revision(existing.component_id, existing.metadata.component_revision)
                    .await?;
                let access = access(retained_start);
                let agent = ManagedAgent {
                    agent_id: agent_id.clone(),
                    component,
                    metadata: existing.metadata,
                    state_oplog_index: existing.state_oplog_index,
                    requester: access.requester(auth_ctx, &self.golem_issuer.to_string()),
                };
                if expected_fingerprint
                    .is_some_and(|expected| expected != agent.metadata.fingerprint)
                {
                    // Nothing is read or changed: an allowed caller learns only that this
                    // incarnation is not found, so the decision records a denial but no allowed
                    // read or control.
                    self.authorize_managed_with(
                        &self.audit.denials_only(),
                        &agent,
                        auth_ctx,
                        &access,
                        surface,
                    )
                    .await?;
                    return Err(WorkerServiceError::AgentNotFound(agent_id.agent_id));
                }
                Ok((agent, retained_start))
            }
            Err(error) if is_agent_not_found(&error) => {
                self.authorize_missing(agent_id, auth_ctx, &access(None), surface)
                    .await?;
                Err(WorkerServiceError::AgentNotFound(agent_id.agent_id))
            }
            Err(error) => Err(error),
        }
    }

    /// Reads the agent, then authorizes `permissions` against its Create entry.
    async fn managed_agent(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: &AuthCtx,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<ManagedAgent> {
        let agent = self
            .read_agent(agent_id, expected_fingerprint, auth_ctx, access, surface)
            .await?;
        self.authorize_managed(&agent, auth_ctx, access, surface)
            .await?;
        Ok(agent)
    }

    async fn authorize_missing(
        &self,
        agent_id: &OwnedAgentId,
        auth_ctx: &AuthCtx,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<()> {
        if auth_ctx.is_system() {
            return Ok(());
        }
        let denied = || access.denied(agent_id.agent_id);
        self.agent_types
            .authorize_environment(agent_id.environment_id, auth_ctx)
            .await
            .map_err(|error| match error {
                RegistryServiceError::Unauthorized(_)
                | RegistryServiceError::NotFound(_)
                | RegistryServiceError::CouldNotAuthenticate(_) => denied(),
                other => other.into(),
            })?;
        let Some(tagged) = self
            .agent_types
            .tagged(agent_id.environment_id, agent_id.agent_id)
            .await?
        else {
            return Ok(());
        };
        let Some(implementer) = tagged.implemented_by else {
            return Ok(());
        };
        let component = self
            .component_service
            .get_revision(implementer.component_id, implementer.component_revision)
            .await?;
        if component.environment_id != agent_id.environment_id {
            return Err(denied());
        }
        let agent = DecidedAgent {
            environment_id: agent_id.environment_id,
            agent_id: agent_id.agent_id,
            agent_type: Some(&tagged.name),
            fingerprint: None,
            owner: agent_owner(&component, agent_id.agent_id, Some(tagged.name.clone())),
        };
        // The agent does not exist: an allowed caller learns only that, so the decision records
        // a denial but no allowed read or control.
        self.decide_on_agent(&self.audit.denials_only(), auth_ctx, agent, access, surface)
            .await
            .map_err(|error| error.hide_denial(denied))
    }

    /// The agent type of the environment's current deployment that has the name, with the
    /// component revision that implements it. A caller without the permission to view the
    /// type's agents gets not found, as from the registry's lookup by names, and the refusal
    /// gets its audit record.
    pub async fn deployed_agent_type(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
        auth_ctx: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(Arc<RegisteredAgentType>, Component)> {
        let not_found = || {
            WorkerServiceError::RegistryServiceError(RegistryServiceError::NotFound(format!(
                "Agent type {agent_type_name} not found"
            )))
        };
        let registered = self
            .agent_types
            .deployed(environment_id, agent_type_name)
            .await?
            .ok_or_else(not_found)?;
        let component = self
            .component_service
            .get_revision(
                registered.implemented_by.component_id,
                registered.implemented_by.component_revision,
            )
            .await?;
        if component.environment_id != environment_id {
            return Err(not_found());
        }
        if !self
            .may_list_agent_type(auth_ctx, &component, agent_type_name)
            .await?
        {
            self.record_type_refusal(auth_ctx, &component, agent_type_name, surface)
                .await;
            return Err(not_found());
        }
        Ok((registered, component))
    }

    /// Authorizes the retained namespace before scanning agents, without requiring its
    /// current implementer. Every returned agent still needs its recorded owner's permission.
    /// A listing makes one decision, on every registration that the caller may see, else on the
    /// first registration. A lookup that the caller may make on no registration is not found,
    /// and its first refusal is the answer that gets a record.
    async fn retained_agent_types(
        &self,
        environment_id: EnvironmentId,
        name: &AgentTypeName,
        auth: &AuthCtx,
        question: TypeQuestion,
    ) -> WorkerResult<Vec<(RegisteredAgentType, Component)>> {
        let not_found =
            || RegistryServiceError::NotFound(format!("Agent type {name} not found")).into();
        let (allowed, refused) = self
            .split_retained_agent_types(environment_id, name, auth)
            .await?;
        match question {
            TypeQuestion::Listing(surface) => {
                let decided = if allowed.is_empty() {
                    &refused[..refused.len().min(1)]
                } else {
                    &allowed[..]
                };
                let components = decided
                    .iter()
                    .map(|(_, component)| component)
                    .collect::<Vec<_>>();
                if !components.is_empty()
                    && !self
                        .decide_type_listing(auth, &components, name, surface)
                        .await?
                {
                    return Err(not_found());
                }
            }
            TypeQuestion::Lookup(surface) => {
                if allowed.is_empty()
                    && let Some((_, component)) = refused.first()
                {
                    self.record_type_refusal(auth, component, name, surface)
                        .await;
                }
            }
        }
        if allowed.is_empty() {
            return Err(not_found());
        }
        Ok(allowed)
    }

    /// The retained registrations of the type that the caller may see, and the ones it may not
    /// see. It records nothing: its caller records the decision that answers the request.
    async fn split_retained_agent_types(
        &self,
        environment_id: EnvironmentId,
        name: &AgentTypeName,
        auth: &AuthCtx,
    ) -> WorkerResult<(
        Vec<(RegisteredAgentType, Component)>,
        Vec<(RegisteredAgentType, Component)>,
    )> {
        let mut allowed = Vec::new();
        let mut refused = Vec::new();
        for registered in self.agent_types.retained(environment_id, name).await? {
            let component = self
                .component_service
                .get_revision(
                    registered.implemented_by.component_id,
                    registered.implemented_by.component_revision,
                )
                .await?;
            if self.may_list_agent_type(auth, &component, name).await? {
                allowed.push((registered, component));
            } else {
                refused.push((registered, component));
            }
        }
        Ok((allowed, refused))
    }

    /// The fingerprint of the incarnation a streaming invocation reaches. An expected
    /// fingerprint must match the existing agent; otherwise the agent is created or joined.
    #[allow(clippy::too_many_arguments)]
    async fn resolve_streaming_callee_fingerprint(
        &self,
        component: &Component,
        target: &RoutedTarget,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: AuthCtx,
        invocation_context: Option<InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        expected: Option<golem_schema::proto::golem::common::Uuid>,
        invocation: InvocationStart,
    ) -> WorkerResult<AgentFingerprint> {
        if expected.is_some() || !target.creates() {
            let expected = expected.map(|expected| AgentFingerprint(uuid::Uuid::from(expected)));
            return match self
                .worker_client
                .get_metadata(&target.agent_id, component.environment_id, false, auth_ctx)
                .await
            {
                Ok(existing)
                    if expected
                        .is_none_or(|expected| existing.metadata.fingerprint == expected) =>
                {
                    Ok(existing.metadata.fingerprint)
                }
                Ok(_) => Err(WorkerServiceError::AgentNotFound(target.agent_id)),
                Err(error) if is_agent_not_found(&error) => {
                    Err(WorkerServiceError::AgentNotFound(target.agent_id))
                }
                Err(error) => Err(error),
            };
        }
        self.worker_client
            .create(
                target,
                environment_variables,
                config,
                true,
                component.account_id,
                component.environment_id,
                auth_ctx,
                invocation_context,
                caller,
                invocation.ancestors.clone(),
                None,
                Some(invocation),
            )
            .await
            .map(|(_, fingerprint)| fingerprint)
    }

    /// Creates the agent of `target`, which `component` implements, or joins it when
    /// `ignore_already_existing` is set. `access` is what the request decides: a creation, or a
    /// methodless upsert.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create(
        &self,
        target: &RoutedTarget,
        component: &Component,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        auth_ctx: AuthCtx,
        invocation_context: Option<golem_api_grpc::proto::golem::worker::InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        access: AgentAccess,
        surface: Surface,
    ) -> WorkerResult<(AgentId, ComponentRevision, AgentFingerprint)> {
        self.authorize_routed(&auth_ctx, component, target, &access, surface)
            .await?;

        let (agent_id, fingerprint) = self
            .worker_client
            .create(
                target,
                environment_variables,
                config,
                ignore_already_existing,
                component.account_id,
                component.environment_id,
                auth_ctx,
                invocation_context,
                caller,
                ancestors,
                idempotency_key,
                None,
            )
            .await?;

        Ok((agent_id, component.revision, fingerprint))
    }

    /// Creates or joins the agent of a create request from the gRPC API: the keyed agent of
    /// `constructor`, or, from an internal caller, the agent without a key at `unkeyed_id`.
    /// With `prepare`, the agent is made ready for an invocation of `method_name`.
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_agent(
        &self,
        component_id: ComponentId,
        constructor: ParsedAgentKey,
        unkeyed_id: Option<AgentId>,
        method_name: Option<String>,
        prepare: bool,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        auth_ctx: AuthCtx,
        invocation_context: Option<golem_api_grpc::proto::golem::worker::InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        invocation: Option<InvocationStart>,
        surface: Surface,
    ) -> WorkerResult<(AgentId, ComponentRevision, AgentFingerprint)> {
        let component = self
            .component_service
            .get_current_by_id(component_id)
            .await?;
        let trusted_internal_caller = matches!(&auth_ctx, AuthCtx::System | AuthCtx::Agent(_));
        let (target, constructor) = match unkeyed_id {
            None => (
                AgentTarget::Key(
                    constructor
                        .canonical_key(&component.metadata)
                        .map_err(WorkerServiceError::TypeChecker)?,
                ),
                None,
            ),
            Some(agent_id) => (AgentTarget::Id(agent_id), Some(constructor)),
        };
        let resource = method_name
            .clone()
            .map(|method_name| AgentResourcePattern::Method(AgentMethodName(method_name)))
            .unwrap_or(AgentResourcePattern::Any);
        let (target, component) = self
            .resolve_requested_target(
                component.environment_id,
                target,
                constructor,
                Some(component_id),
                trusted_internal_caller,
                None,
                &auth_ctx,
                AgentAccess::new(
                    CatalogOperation::CreateAgent,
                    Resource::None,
                    [AgentPermission::Agent(AgentVerb::Invoke, resource.clone())],
                ),
                surface,
            )
            .await?;
        if prepare {
            let method_name = method_name.ok_or_else(|| {
                WorkerServiceError::TypeChecker("Missing method name".to_string())
            })?;
            self.prepare_for_invocation(
                &target,
                &component,
                method_name,
                environment_variables,
                config,
                ignore_already_existing,
                auth_ctx,
                invocation_context,
                caller,
                ancestors,
                idempotency_key,
                freshness_disposition,
                invocation,
                surface,
            )
            .await
        } else {
            self.create(
                &target,
                &component,
                environment_variables,
                config,
                ignore_already_existing,
                auth_ctx,
                invocation_context,
                caller,
                ancestors,
                idempotency_key,
                AgentAccess::create_agent(resource),
                surface,
            )
            .await
        }
    }

    /// Creates or joins the agent of `target` for an invocation of `method_name`.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_for_invocation(
        &self,
        target: &RoutedTarget,
        component: &Component,
        method_name: String,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        auth_ctx: AuthCtx,
        invocation_context: Option<golem_api_grpc::proto::golem::worker::InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        invocation: Option<InvocationStart>,
        surface: Surface,
    ) -> WorkerResult<(AgentId, ComponentRevision, AgentFingerprint)> {
        if invocation
            .as_ref()
            .is_some_and(|start| start.method_name.as_deref() != Some(method_name.as_str()))
        {
            return Err(WorkerServiceError::TypeChecker(
                "creation context does not match the prepared method".into(),
            ));
        }
        self.authorize_routed(
            &auth_ctx,
            component,
            target,
            &AgentAccess::invoke(&method_name),
            surface,
        )
        .await?;

        let (agent_id, fingerprint) = self
            .worker_client
            .prepare(
                target,
                environment_variables,
                config,
                ignore_already_existing,
                component.account_id,
                component.environment_id,
                auth_ctx,
                invocation_context,
                caller,
                ancestors,
                idempotency_key,
                freshness_disposition,
                invocation,
            )
            .await?;

        Ok((agent_id, component.revision, fingerprint))
    }

    pub async fn connect(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<ConnectWorkerStream> {
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::ViewAgent,
                    AgentVerb::View,
                    AgentResourcePattern::Empty,
                ),
                surface,
            )
            .await?;
        let account_id = agent.component.account_id;

        let stream = self
            .worker_client
            .connect(
                &agent_id.agent_id,
                agent_id.environment_id,
                account_id,
                auth_ctx,
            )
            .await?;

        self.limit_service
            .update_worker_connection_limit(account_id, &agent_id.agent_id, true)
            .await?;

        Ok(ConnectWorkerStream::new(
            stream,
            agent_id.agent_id,
            account_id,
            self.limit_service.clone(),
        ))
    }

    pub async fn delete(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
        origin: RequestOrigin,
    ) -> WorkerResult<()> {
        // Deleting an agent that does not exist is an error, and that answer has to survive
        // the routing layer's retries. A retried delete cannot tell "I already deleted it"
        // from "it was never here", but a read can, so the read settles whether the agent
        // was there when the caller asked, before any delete goes out.
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::DeleteAgent,
                    AgentVerb::Delete,
                    AgentResourcePattern::Empty,
                )
                .with_origin(&origin),
                surface,
            )
            .await?;

        self.worker_client
            .delete(
                &agent_id.agent_id,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                auth_ctx,
            )
            .await?;

        Ok(())
    }

    pub async fn complete_promise(
        &self,
        environment_id: EnvironmentId,
        promise_id: PromiseId,
        data: Vec<u8>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<bool> {
        let agent_id = OwnedAgentId::new(environment_id, &promise_id.agent_id);
        self.managed_agent(
            &agent_id,
            None,
            &auth_ctx,
            &AgentAccess::promise(
                promise_id.clone(),
                AgentPermission::Agent(AgentVerb::Invoke, AgentResourcePattern::Any),
            ),
            surface,
        )
        .await?;

        let result = self
            .worker_client
            .complete_promise(&promise_id, data, environment_id, auth_ctx)
            .await?;

        Ok(result)
    }

    /// Interrupts the agent as the worker service's own work: the cleanup of an unfinished HTTP
    /// session. No caller asks for it, so it makes no decision, and the `Interrupted` entry
    /// names no requester.
    pub async fn interrupt(&self, agent_id: &OwnedAgentId) -> WorkerResult<()> {
        let existing = self
            .worker_client
            .get_metadata(
                &agent_id.agent_id,
                agent_id.environment_id,
                false,
                AuthCtx::System,
            )
            .await?;

        self.worker_client
            .interrupt(
                &agent_id.agent_id,
                agent_id.environment_id,
                existing.metadata.fingerprint,
                AuthCtx::System,
            )
            .await?;

        Ok(())
    }

    /// Simulates a crash of the agent: the executor records a `SimulatedCrash` with the caller as
    /// its requester, then restarts the agent from its oplog.
    pub async fn simulate_crash(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
        origin: RequestOrigin,
    ) -> WorkerResult<()> {
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::SimulateCrash,
                    AgentVerb::SimulateCrash,
                    AgentResourcePattern::Empty,
                )
                .with_origin(&origin),
                surface,
            )
            .await?;

        self.worker_client
            .simulate_crash(
                &agent_id.agent_id,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                agent.requester,
                auth_ctx,
            )
            .await?;

        Ok(())
    }

    pub async fn get_metadata(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentMetadataDto> {
        if !self
            .agent_types
            .is_agent_address(agent_id.environment_id, agent_id.agent_id)
            .await?
        {
            self.authorize_missing(
                agent_id,
                &auth_ctx,
                &AgentAccess::unclassified([AgentPermission::Agent(
                    AgentVerb::View,
                    AgentResourcePattern::Empty,
                )]),
                surface,
            )
            .await?;
            return Err(WorkerServiceError::AgentNotFound(agent_id.agent_id));
        }
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::ViewAgent,
                    AgentVerb::View,
                    AgentResourcePattern::Empty,
                ),
                surface,
            )
            .await?;
        Ok(agent.metadata)
    }

    /// The agent's fingerprint and the index of its latest oplog entry other than an invocation
    /// settlement, from one metadata read. Read-only HTTP validators name this pair.
    pub async fn get_state_validator(
        &self,
        agent_id: &OwnedAgentId,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(AgentFingerprint, OplogIndex)> {
        let agent = self
            .managed_agent(
                agent_id,
                None,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::ViewAgent,
                    AgentVerb::View,
                    AgentResourcePattern::Empty,
                ),
                surface,
            )
            .await?;
        Ok((agent.metadata.fingerprint, agent.state_oplog_index))
    }

    /// Lists existing agents of a retained type, including removed declarations.
    ///
    /// With `page_scan`, the call is a call of a listing page. It fails with "not found" only
    /// before the executor scans: a page takes a "not found" as a type with no agents that cost
    /// nothing, so a "not found" after the scan becomes an internal error that fails the page.
    #[allow(clippy::too_many_arguments)]
    pub async fn find_metadata(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
        component_name: Option<&str>,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
        page_scan: Option<PageScanRequest>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<FoundAgents<AgentMetadataDto>> {
        let registered = self
            .retained_agent_types(
                environment_id,
                agent_type_name,
                &auth_ctx,
                TypeQuestion::Listing(surface),
            )
            .await?;

        self.find_retained_metadata(
            registered[0].0.type_id,
            &registered[0].1,
            environment_id,
            agent_type_name,
            component_name,
            filter,
            cursor,
            count,
            precise,
            page_scan,
            auth_ctx,
        )
        .await
        .map_err(|error| match page_scan {
            Some(_) if error.is_not_found() => WorkerServiceError::Internal(format!(
                "A listing page call failed after its scan: {}",
                error.to_safe_string()
            )),
            _ => error,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_retained_metadata(
        &self,
        type_id: TypeId,
        listing_component: &Component,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
        component_name: Option<&str>,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
        page_scan: Option<PageScanRequest>,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<FoundAgents<AgentMetadataDto>> {
        let found = self
            .worker_client
            .find_metadata(
                type_id,
                filter,
                cursor,
                count,
                precise,
                page_scan,
                environment_id,
                auth_ctx.clone(),
            )
            .await?;
        let mut rows = Vec::with_capacity(found.agents.len());
        for agent in found.agents {
            let component = self
                .component_service
                .get_revision(agent.component_id, agent.metadata.component_revision)
                .await?;
            if component_name.is_some_and(|name| name != component.component_name.0) {
                continue;
            }
            let target = DecisionTarget::Agent(DecisionAgentTarget {
                environment_id,
                agent_type: agent_type_name.clone(),
                agent_id: agent.metadata.agent_id,
                fingerprint: Some(agent.metadata.fingerprint),
            });
            let check = agent_type_check(&component, agent_type_name);
            rows.push((target, check, agent.metadata));
        }
        let listing = list_agents(listing_component)?;
        let visible = if auth_ctx.is_system() {
            rows.iter()
                .map(|(target, ..)| target.clone())
                .collect::<Vec<_>>()
        } else {
            let authorizer = CompatibilityAuthorizer::new(&auth_ctx, Vec::new()).with_row_checks(
                rows.iter()
                    .map(|(target, check, ..)| (target.clone(), vec![check.clone()])),
            );
            let request = self.entry_request(&auth_ctx, listing);
            authorizer
                .filter(
                    &request,
                    rows.iter().map(|(target, ..)| target.clone()).collect(),
                )
                .await
        };
        let metadata = rows
            .into_iter()
            .filter(|(target, ..)| visible.contains(target))
            .map(|(_, _, metadata)| metadata)
            .collect();
        Ok(FoundAgents {
            cursor: found.cursor,
            agents: metadata,
            page_scan: found.page_scan,
        })
    }

    /// `caller` is who asked for the resume when the request names one, as an agent's request
    /// does; `None` names the acting account of `auth_ctx`. The agent records it.
    pub async fn resume(
        &self,
        agent_id: &OwnedAgentId,
        force: bool,
        wake: bool,
        expected_fingerprint: Option<AgentFingerprint>,
        caller: Option<Caller>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<()> {
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::ResumeAgent,
                    AgentVerb::Resume,
                    AgentResourcePattern::Empty,
                )
                .called_by(caller),
                surface,
            )
            .await?;

        self.worker_client
            .resume(
                &agent_id.agent_id,
                force,
                wake,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                agent.requester,
                auth_ctx,
            )
            .await?;

        Ok(())
    }

    /// `requester` is who asked for the update, which the agent records; `None` records the
    /// acting account of `auth_ctx`.
    #[allow(clippy::too_many_arguments)]
    pub async fn update(
        &self,
        agent_id: &OwnedAgentId,
        update_mode: AgentUpdateMode,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Option<Caller>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<OplogIndex> {
        self.require_agent_address(
            agent_id,
            &auth_ctx,
            AgentVerb::UpdateRevision,
            AgentResourcePattern::Empty,
            surface,
        )
        .await?;
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::update_revision(requester.clone()),
                surface,
            )
            .await?;

        self.worker_client
            .update(
                &agent_id.agent_id,
                update_mode,
                target_revision,
                disable_wakeup,
                agent.requester,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                auth_ctx,
            )
            .await
    }

    /// Reads an oplog page. With `range`, the read is a range read: it reads no entry after
    /// `range.to`, and the response accounts its scan. `claims` asks for the users' verified
    /// claims among the callers. With no start or cursor, the service uses the retained start.
    /// It authorizes the page window before the executor reads the page or resolves its claims.
    pub async fn get_oplog(
        &self,
        agent_id: &OwnedAgentId,
        from_oplog_index: Option<OplogIndex>,
        cursor: Option<OplogCursor>,
        count: u64,
        expected_fingerprint: Option<AgentFingerprint>,
        range: Option<OplogRangeRead>,
        claims: ClaimVisibility,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> Result<GetOplogResponse, WorkerServiceError> {
        let start = cursor
            .as_ref()
            .map(|cursor| cursor.next_oplog_index)
            .or(from_oplog_index.map(|index| index.as_u64()));
        let to = range.as_ref().map(|range| range.to.into());
        let access = |retained_start: Option<OplogIndex>| {
            AgentAccess::new(
                CatalogOperation::ReadAgentOplog,
                Resource::None,
                [AgentPermission::Oplog(oplog_page_window(
                    start
                        .or(retained_start.map(|index| index.as_u64()))
                        .unwrap_or(1)
                        .max(1),
                    count,
                    to,
                ))],
            )
        };
        let (agent, retained_start) = self
            .read_agent_with_access(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                start.is_none(),
                access,
                surface,
            )
            .await?;
        self.authorize_managed(&agent, &auth_ctx, &access(retained_start), surface)
            .await?;

        self.worker_client
            .get_oplog(
                &agent_id.agent_id,
                if start.is_none() {
                    retained_start
                } else {
                    from_oplog_index
                },
                cursor,
                count,
                range,
                claims,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                auth_ctx,
            )
            .await
    }

    /// Reads one oplog entry in full. Oplog pages omit the entries that are too large for them;
    /// this returns such an entry. `component_revision` is the revision that the page reported
    /// for the omitted entry; without it, the executor scans the oplog for it. `claims`
    /// reaches the executor only after the oplog read check.
    pub async fn get_oplog_entry(
        &self,
        agent_id: &OwnedAgentId,
        oplog_index: OplogIndex,
        component_revision: Option<ComponentRevision>,
        expected_fingerprint: Option<AgentFingerprint>,
        claims: ClaimVisibility,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> Result<PublicOplogEntryWithIndex, WorkerServiceError> {
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::new(
                    CatalogOperation::ReadAgentOplog,
                    Resource::None,
                    [AgentPermission::Oplog(OplogResourcePattern::range(
                        Some(oplog_index.into()),
                        Some(oplog_index.into()),
                    ))],
                ),
                surface,
            )
            .await?;

        self.worker_client
            .get_oplog_entry(
                &agent_id.agent_id,
                oplog_index,
                component_revision,
                claims,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                auth_ctx,
            )
            .await
    }

    /// Searches the oplog. `claims` reaches the executor only after the oplog read
    /// check.
    pub async fn search_oplog(
        &self,
        agent_id: &OwnedAgentId,
        cursor: Option<OplogCursor>,
        count: u64,
        query: String,
        expected_fingerprint: Option<AgentFingerprint>,
        claims: ClaimVisibility,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> Result<GetOplogResponse, WorkerServiceError> {
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::new(
                    CatalogOperation::ReadAgentOplog,
                    Resource::None,
                    [AgentPermission::Oplog(OplogResourcePattern::Any)],
                ),
                surface,
            )
            .await?;

        self.worker_client
            .search_oplog(
                &agent_id.agent_id,
                cursor,
                count,
                query,
                claims,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                auth_ctx,
            )
            .await
    }

    /// Reads a page of the agent's recorded output: the `Log` entries of its oplog, which hold
    /// its stdout, stderr and `wasi:logging` output. It is the output that the live stream
    /// shows, so it needs the stream's `agent : view`, not an oplog read, and it returns only the
    /// output: not the attribution or the trace context of the entries. The read never loads
    /// the agent. It reads the incarnation that it authorized.
    pub async fn get_agent_log(
        &self,
        agent_id: &OwnedAgentId,
        cursor: Option<OplogCursor>,
        count: u64,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> Result<AgentLogPage, WorkerServiceError> {
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::ReadAgentOutput,
                    AgentVerb::View,
                    AgentResourcePattern::Empty,
                ),
                surface,
            )
            .await?;

        let page = self
            .worker_client
            .get_agent_log(
                &agent_id.agent_id,
                cursor,
                count,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                auth_ctx,
            )
            .await?;
        Ok(page.into())
    }

    /// Lists the node at `path` of the agent in `mode`, and gives where the listing found the
    /// files.
    pub async fn get_file_system_node(
        &self,
        agent_id: &OwnedAgentId,
        path: CanonicalFilePath,
        mode: FileReadMode,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(FileReadSource, Vec<ComponentFileSystemNode>)> {
        let raw_path = unescape_file_read_path(&path)?;
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::new(
                    CatalogOperation::ListFiles,
                    Resource::Path(path.as_abs_str().to_string()),
                    [
                        AgentPermission::filesystem(FilesystemVerb::Stat, &path)?,
                        AgentPermission::filesystem(FilesystemVerb::List, &path)?,
                    ],
                ),
                surface,
            )
            .await?;

        match self
            .worker_client
            .get_file_system_node(
                &agent_id.agent_id,
                raw_path,
                mode,
                agent_id.environment_id,
                agent.component.account_id,
                auth_ctx,
            )
            .await
        {
            Err(WorkerServiceError::FileNotFound(_)) => Err(WorkerServiceError::FileNotFound(path)),
            result => result,
        }
    }

    pub async fn get_agent_wallet(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<Vec<StoredCard>> {
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::agent(
                    CatalogOperation::ViewAgent,
                    AgentVerb::View,
                    AgentResourcePattern::Empty,
                ),
                surface,
            )
            .await?;

        self.worker_client
            .get_agent_wallet(
                &agent_id.agent_id,
                agent_id.environment_id,
                agent.component.account_id,
                auth_ctx,
            )
            .await
    }

    /// Reads a path from an existing agent selected by an authorized HTTP filesystem mount.
    /// Key selection verifies ownership before reading and never creates the agent.
    pub(crate) async fn read_mounted_file(
        &self,
        component_id: ComponentId,
        agent_type: &AgentTypeName,
        constructor: Option<&ParsedAgentKey>,
        binding: AgentBinding,
        path: &str,
        selection: FileByteSelection,
        environment_id: EnvironmentId,
        account_id: AccountId,
        surface: Surface,
    ) -> WorkerResult<FileReadResponse> {
        validate_file_read_path(path)?;
        // A mounted route takes the raw path, not the escaped form of a listing, so it keeps
        // refusing the names that only the escaped form can name.
        if path.chars().any(|c| c.is_control() || c == '\\') {
            return Err(FileReadError::InvalidTarget.into());
        }
        // The access names the file by its escaped form, as a REST read does, so an asterisk in
        // the name is not a wildcard.
        let escaped = CanonicalFilePath::from_abs_str(&escape_file_path(path.as_bytes()))
            .map_err(|_| FileReadError::InvalidTarget)?;
        let path =
            CanonicalFilePath::from_abs_str(path).map_err(|_| FileReadError::InvalidTarget)?;
        let (registered, component) = self
            .implementing_component(component_id, agent_type)
            .await?;
        if component.environment_id != environment_id {
            return Err(WorkerServiceError::TypeChecker(
                "The component does not belong to the route's environment".to_string(),
            ));
        }
        let (target, key) = match (binding, constructor) {
            (AgentBinding::Constructor, Some(constructor)) => {
                let key = constructor
                    .canonical_key(&component.metadata)
                    .map_err(WorkerServiceError::TypeChecker)?;
                (
                    RoutedTarget::keyed(
                        environment_id,
                        registered.type_id,
                        &component,
                        constructor,
                    )?,
                    Some(key),
                )
            }
            (AgentBinding::Id(agent_id), None) => (
                RoutedTarget::existing(agent_id, Some(agent_type.clone())),
                None,
            ),
            _ => {
                return Err(WorkerServiceError::TypeChecker(
                    "Mounted files require a key or ID selection".into(),
                ));
            }
        };
        let agent_id = target.agent_id;
        if agent_id.type_id() != Some(registered.type_id) {
            return Err(WorkerServiceError::AgentNotFound(agent_id));
        }
        let agent = self
            .managed_agent(
                &OwnedAgentId::new(environment_id, &agent_id),
                None,
                &AuthCtx::System,
                &AgentAccess::new(
                    CatalogOperation::ReadFile,
                    Resource::Path(escaped.as_abs_str().to_string()),
                    [AgentPermission::filesystem(FilesystemVerb::Read, &escaped)?],
                ),
                surface,
            )
            .await
            .map_err(|error| {
                if is_agent_not_found(&error) {
                    WorkerServiceError::AgentNotFound(agent_id)
                } else {
                    error
                }
            })?;
        if agent.metadata.agent_type_name.as_ref() != Some(agent_type) {
            return Err(WorkerServiceError::AgentNotFound(agent_id));
        }
        if let Some(key) = &key
            && agent.metadata.canonical_key.as_deref() != Some(key.to_string().as_str())
        {
            return Err(WorkerExecutorError::AgentKeyCollision {
                agent_id,
                requested_key: key.to_string(),
            }
            .into());
        }
        self.worker_client
            .get_file_contents(
                &target,
                path,
                selection,
                FileReadMode::Live,
                environment_id,
                account_id,
                AuthCtx::System,
            )
            .await
            .map_err(|error| {
                if is_agent_not_found(&error) {
                    WorkerServiceError::AgentNotFound(agent_id)
                } else {
                    error
                }
            })
    }

    /// Reads the file at `path` of the agent in `mode`, and gives where the read found it with the
    /// bytes of the file.
    pub async fn get_file_contents(
        &self,
        agent_id: &OwnedAgentId,
        path: CanonicalFilePath,
        mode: FileReadMode,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(
        FileReadSource,
        Pin<Box<dyn Stream<Item = WorkerResult<Bytes>> + Send + 'static>>,
    )> {
        let raw_path = unescape_file_read_path(&path)?;
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::new(
                    CatalogOperation::ReadFile,
                    Resource::Path(path.as_abs_str().to_string()),
                    [AgentPermission::filesystem(FilesystemVerb::Read, &path)?],
                ),
                surface,
            )
            .await?;

        let contents_stream = self
            .worker_client
            .get_file_contents(
                &RoutedTarget::existing(agent_id.agent_id, agent.metadata.agent_type_name.clone()),
                raw_path,
                FileByteSelection::Full,
                mode,
                agent_id.environment_id,
                agent.component.account_id,
                auth_ctx,
            )
            .await?;
        match contents_stream.head {
            FileReadHead::File(_) => Ok((
                contents_stream.source,
                Box::pin(
                    contents_stream
                        .body
                        .map(|item| item.map_err(WorkerServiceError::FileRead)),
                ),
            )),
            FileReadHead::Absent => Err(WorkerServiceError::FileNotFound(path)),
            FileReadHead::NotRegular | FileReadHead::Symlink => {
                Err(WorkerServiceError::BadFileType(path))
            }
            FileReadHead::PermissionDenied => {
                Err(WorkerExecutorError::permission_denied("filesystem read denied").into())
            }
        }
    }

    /// The name of the plugin that the agent's type installs at the priority, from the
    /// component revision the agent runs.
    fn agent_plugin_name(
        agent: &ManagedAgent,
        plugin_priority: PluginPriority,
    ) -> WorkerResult<String> {
        let agent_type = agent.metadata.agent_type_name.clone().ok_or_else(|| {
            WorkerServiceError::TypeChecker("The agent has no agent type".to_string())
        })?;
        agent
            .component
            .metadata
            .agent_type_plugins(&agent_type)
            .and_then(|plugins| {
                plugins
                    .iter()
                    .find(|plugin| plugin.priority == plugin_priority)
            })
            .map(|plugin| plugin.plugin_name.clone())
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!(
                    "Plugin priority {} is not installed for agent type {}",
                    plugin_priority.0, agent_type.0
                ))
            })
    }

    async fn plugin_agent(
        &self,
        agent_id: &OwnedAgentId,
        plugin_priority: PluginPriority,
        verb: AgentVerb,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<ManagedAgent> {
        let operation = if verb == AgentVerb::DeactivatePlugin {
            CatalogOperation::DeactivateProcessor
        } else {
            CatalogOperation::ActivateProcessor
        };
        let access = |resource| AgentAccess::agent(operation, verb, resource);
        let agent = self
            .read_agent(
                agent_id,
                expected_fingerprint,
                auth_ctx,
                &access(AgentResourcePattern::Any),
                surface,
            )
            .await?;
        let plugin_name = Self::agent_plugin_name(&agent, plugin_priority);
        let plugin_name = match plugin_name {
            Ok(plugin_name) => plugin_name,
            Err(error) => {
                self.authorize_managed(
                    &agent,
                    auth_ctx,
                    &access(AgentResourcePattern::Any),
                    surface,
                )
                .await?;
                return Err(error);
            }
        };
        self.authorize_managed(
            &agent,
            auth_ctx,
            &access(AgentResourcePattern::PluginName(AgentPluginName(
                plugin_name,
            ))),
            surface,
        )
        .await?;
        Ok(agent)
    }

    pub async fn activate_plugin(
        &self,
        agent_id: &OwnedAgentId,
        plugin_priority: PluginPriority,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<()> {
        let agent = self
            .plugin_agent(
                agent_id,
                plugin_priority,
                AgentVerb::ActivatePlugin,
                expected_fingerprint,
                &auth_ctx,
                surface,
            )
            .await?;

        self.worker_client
            .activate_plugin(
                &agent_id.agent_id,
                plugin_priority,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                agent.requester,
                auth_ctx,
            )
            .await
    }

    pub async fn deactivate_plugin(
        &self,
        agent_id: &OwnedAgentId,
        plugin_priority: PluginPriority,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<()> {
        let agent = self
            .plugin_agent(
                agent_id,
                plugin_priority,
                AgentVerb::DeactivatePlugin,
                expected_fingerprint,
                &auth_ctx,
                surface,
            )
            .await?;

        self.worker_client
            .deactivate_plugin(
                &agent_id.agent_id,
                plugin_priority,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                agent.requester,
                auth_ctx,
            )
            .await
    }

    /// Forks the source agent into `target_agent_id`, or, without one, into a new ID that
    /// Golem issues with the source's type tag. Returns the fork's ID. `caller` is the
    /// forking caller the target records; `None` records the account of `auth_ctx`.
    pub async fn fork_worker(
        &self,
        source_agent_id: &OwnedAgentId,
        target_agent_id: Option<AgentId>,
        oplog_index_cut_off: OplogIndex,
        caller: Option<Caller>,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentId> {
        self.require_agent_address(
            source_agent_id,
            &auth_ctx,
            AgentVerb::Fork,
            AgentResourcePattern::Empty,
            surface,
        )
        .await?;
        let agent = self
            .managed_agent(
                source_agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::fork(caller.clone()),
                surface,
            )
            .await?;

        let target_agent_id = match target_agent_id {
            Some(target_agent_id) => target_agent_id,
            None => {
                let type_id = source_agent_id.agent_id.type_id().ok_or_else(|| {
                    WorkerServiceError::TypeChecker(
                        "An agent without an agent type cannot be forked".to_string(),
                    )
                })?;
                AgentId::random(type_id)
            }
        };
        let caller = caller.unwrap_or_else(|| self.rest_caller(&auth_ctx));
        self.worker_client
            .fork_worker(
                &source_agent_id.agent_id,
                &target_agent_id,
                oplog_index_cut_off,
                source_agent_id.environment_id,
                agent.component.account_id,
                agent.component.account_email.clone(),
                caller,
                agent.metadata.fingerprint,
                auth_ctx,
            )
            .await?;

        Ok(target_agent_id)
    }

    pub async fn revert_worker(
        &self,
        agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: AuthCtx,
        surface: Surface,
        origin: RequestOrigin,
    ) -> WorkerResult<()> {
        self.revert_worker_prepared(
            agent_id,
            target,
            None,
            expected_fingerprint,
            None,
            auth_ctx,
            surface,
            origin,
        )
        .await
    }

    /// `caller` is who asked for the revert when the request names one, as an agent's request
    /// does; `None` names the acting account of `auth_ctx`. The agent records it.
    pub async fn revert_worker_prepared(
        &self,
        agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
        prepared_revert: Option<ResolvedRevert>,
        expected_fingerprint: Option<AgentFingerprint>,
        caller: Option<Caller>,
        auth_ctx: AuthCtx,
        surface: Surface,
        origin: RequestOrigin,
    ) -> WorkerResult<()> {
        self.require_agent_address(
            agent_id,
            &auth_ctx,
            AgentVerb::Revert,
            AgentResourcePattern::Any,
            surface,
        )
        .await?;
        let access = |resource| {
            AgentAccess::agent(CatalogOperation::RevertAgent, AgentVerb::Revert, resource)
                .called_by(caller.clone())
                .with_origin(&origin)
        };
        let agent = self
            .read_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &access(AgentResourcePattern::Any),
                surface,
            )
            .await?;

        let resolved_revert = match &target {
            RevertWorkerTarget::RevertToOplogIndex(_) => {
                if prepared_revert.is_some() {
                    return Err(WorkerExecutorError::invalid_request(
                        "Resolved revert must only be supplied for a count-based revert",
                    )
                    .into());
                }
                None
            }
            RevertWorkerTarget::RevertLastInvocations(target) => match prepared_revert {
                Some(resolved) => Some(resolved),
                None => match self
                    .worker_client
                    .resolve_revert_last_invocations(
                        &agent_id.agent_id,
                        target.number_of_invocations,
                        agent_id.environment_id,
                        auth_ctx.clone(),
                    )
                    .await
                {
                    Ok(resolved) => Some(resolved),
                    // The resolution failure describes the agent's history, so only a caller
                    // that may revert the agent at any cutoff sees it.
                    Err(error) => {
                        self.authorize_managed(
                            &agent,
                            &auth_ctx,
                            &access(AgentResourcePattern::Any),
                            surface,
                        )
                        .await?;
                        return Err(error);
                    }
                },
            },
        };
        let last_oplog_index = resolved_revert
            .as_ref()
            .map(|resolved| resolved.last_oplog_index)
            .unwrap_or_else(|| match &target {
                RevertWorkerTarget::RevertToOplogIndex(target) => target.last_oplog_index,
                RevertWorkerTarget::RevertLastInvocations(_) => unreachable!(),
            });
        self.authorize_managed(
            &agent,
            &auth_ctx,
            &access(AgentResourcePattern::OplogIndex(last_oplog_index.into())),
            surface,
        )
        .await?;

        self.worker_client
            .revert_worker(
                &agent_id.agent_id,
                target,
                resolved_revert,
                agent_id.environment_id,
                agent.metadata.fingerprint,
                agent.requester,
                auth_ctx,
            )
            .await?;

        Ok(())
    }

    /// `caller` is who asked for the cancel when the request names one, as an agent's request
    /// does; `None` names the acting account of `auth_ctx`. The agent records it.
    pub async fn cancel_invocation(
        &self,
        agent_id: &OwnedAgentId,
        idempotency_key: &IdempotencyKey,
        expected_fingerprint: Option<AgentFingerprint>,
        caller: Option<Caller>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<bool> {
        let named = caller.is_some();
        let accepted_id = parse_final_invocation_id(&idempotency_key.value)?;
        let invocation_id = AgentInvocationIdPattern::Uuid(accepted_id.0);
        let agent = self
            .managed_agent(
                agent_id,
                expected_fingerprint,
                &auth_ctx,
                &AgentAccess::on_invocation(
                    CatalogOperation::CancelInvocation,
                    accepted_id,
                    AgentPermission::Agent(
                        AgentVerb::CancelInvocation,
                        AgentResourcePattern::InvocationId(invocation_id),
                    ),
                )
                .called_by(caller),
                surface,
            )
            .await?;

        self.worker_client
            .cancel_invocation(
                &agent_id.agent_id,
                &accepted_id,
                agent_id.environment_id,
                effect_requester(&auth_ctx, named, agent.requester),
                auth_ctx,
                Some(agent.metadata.fingerprint),
            )
            .await
    }

    /// The target, not the routing service, authorizes the persisted starter or manager.
    pub async fn invocation_handle(
        &self,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess>
    {
        let auth: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        if !matches!(auth, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(WorkerExecutorError::invalid_request(
                "invocation handles require an authenticated internal caller",
            )
            .into());
        }
        self.worker_client.invocation_handle(request).await
    }

    pub async fn process_oplog_entries(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        idempotency_key: golem_common::model::InvocationId,
        _account_id: AccountId,
        config: Vec<golem_api_grpc::proto::golem::worker::TypedAgentConfigEntry>,
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
        first_entry_index: OplogIndex,
        entries: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
        auth_ctx: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
    ) -> WorkerResult<()> {
        auth_ctx
            .authorize_system_only("process oplog entries")
            .map_err(AuthServiceError::Unauthorized)?;

        let component = self
            .component_service
            .get_revision(component_id, component_revision)
            .await?;

        self.worker_client
            .process_oplog_entries(
                target_agent_id,
                environment_id,
                component_id,
                component_revision,
                idempotency_key,
                component.account_id,
                config,
                metadata,
                first_entry_index,
                entries,
                auth_ctx,
                caller,
            )
            .await
    }

    pub async fn control_durable_stream_attachment(
        &self,
        producer_agent_id: &AgentId,
        producer_environment_id: EnvironmentId,
        consumer_agent_id: &AgentId,
        consumer_environment_id: EnvironmentId,
        expected_consumer_fingerprint: AgentFingerprint,
        payload: Vec<u8>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<bool> {
        self.managed_agent(
            &OwnedAgentId::new(producer_environment_id, producer_agent_id),
            None,
            &auth_ctx,
            &AgentAccess::unclassified([AgentPermission::Agent(
                AgentVerb::Invoke,
                AgentResourcePattern::Any,
            )]),
            surface,
        )
        .await?;
        self.worker_client
            .control_durable_stream_attachment(
                producer_agent_id,
                producer_environment_id,
                consumer_agent_id,
                consumer_environment_id,
                expected_consumer_fingerprint,
                payload,
                auth_ctx,
            )
            .await
    }

    pub async fn read_durable_stream_segment(
        &self,
        producer_agent_id: &AgentId,
        producer_environment_id: EnvironmentId,
        consumer_agent_id: Option<&AgentId>,
        consumer_environment_id: Option<EnvironmentId>,
        expected_consumer_fingerprint: Option<AgentFingerprint>,
        payload: Vec<u8>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<Vec<u8>> {
        let read: golem_common::model::durable_stream::DurableStreamReadRequest =
            golem_common::serialization::deserialize(&payload)
                .map_err(|error| WorkerServiceError::Internal(error.to_string()))?;
        match read {
            golem_common::model::durable_stream::DurableStreamReadRequest::AttachedConsumer(_) => {
                self.managed_agent(
                    &OwnedAgentId::new(producer_environment_id, producer_agent_id),
                    None,
                    &auth_ctx,
                    &AgentAccess::unclassified([AgentPermission::Agent(
                        AgentVerb::View,
                        AgentResourcePattern::Any,
                    )]),
                    surface,
                )
                .await?;
            }
            golem_common::model::durable_stream::DurableStreamReadRequest::AuthorizedExport(_) => {
                auth_ctx
                    .authorize_system_only("read authorized durable stream export")
                    .map_err(AuthServiceError::Unauthorized)?;
            }
        }
        self.worker_client
            .read_durable_stream_segment(
                producer_agent_id,
                producer_environment_id,
                consumer_agent_id,
                consumer_environment_id,
                expected_consumer_fingerprint,
                payload,
                auth_ctx,
            )
            .await
    }

    pub async fn deliver_card_transfer(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        card: StoredCard,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        auth_ctx
            .authorize_system_only("deliver permission card transfer")
            .map_err(AuthServiceError::Unauthorized)?;

        self.worker_client
            .deliver_card_transfer(
                target_agent_id,
                environment_id,
                transfer_id,
                source_card_id,
                card,
                auth_ctx,
            )
            .await
    }

    /// Resolves a target that an internal caller sends. A key target, or an ID target with a
    /// constructor, may create the agent, which `component_id` implements; only a trusted
    /// internal caller may name the ID of an agent to create. An ID target alone names an
    /// existing agent, and the request is authorized against its Create entry.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn resolve_requested_target(
        &self,
        environment_id: EnvironmentId,
        target: AgentTarget,
        constructor: Option<ParsedAgentKey>,
        component_id: Option<ComponentId>,
        trusted_internal_caller: bool,
        expected_fingerprint: Option<AgentFingerprint>,
        auth_ctx: &AuthCtx,
        access: AgentAccess,
        surface: Surface,
    ) -> WorkerResult<(RoutedTarget, Component)> {
        match (target, constructor) {
            (AgentTarget::Key(key), None) => {
                let component = self
                    .creating_component(environment_id, component_id)
                    .await?;
                let registered = self
                    .agent_types
                    .deployed(environment_id, key.agent_type())
                    .await?
                    .ok_or_else(|| {
                        WorkerServiceError::TypeChecker(format!(
                            "Agent type {} is not deployed",
                            key.agent_type()
                        ))
                    })?;
                let target = RoutedTarget::keyed(
                    environment_id,
                    registered.type_id,
                    &component,
                    &ParsedAgentKey::from(key),
                )?;
                self.authorize_routed(auth_ctx, &component, &target, &access, surface)
                    .await?;
                Ok((target, component))
            }
            (AgentTarget::Id(agent_id), Some(constructor)) => {
                if !trusted_internal_caller {
                    return Err(WorkerServiceError::TypeChecker(
                        "Only an internal caller may create an agent at a given ID".to_string(),
                    ));
                }
                let component = self
                    .creating_component(environment_id, component_id)
                    .await?;
                let target = RoutedTarget::unkeyed(agent_id, &component, &constructor)?;
                self.authorize_routed(auth_ctx, &component, &target, &access, surface)
                    .await?;
                Ok((target, component))
            }
            (AgentTarget::Id(agent_id), None) => {
                let agent = self
                    .managed_agent(
                        &OwnedAgentId::new(environment_id, &agent_id),
                        expected_fingerprint,
                        auth_ctx,
                        &access,
                        surface,
                    )
                    .await?;
                Ok((agent.routed(), agent.component))
            }
            (AgentTarget::Key(_), Some(_)) => Err(WorkerServiceError::TypeChecker(
                "A key target has no separate constructor".to_string(),
            )),
        }
    }

    /// The component that implements the agent type of a request that creates an agent.
    pub(crate) async fn creating_component(
        &self,
        environment_id: EnvironmentId,
        component_id: Option<ComponentId>,
    ) -> WorkerResult<Component> {
        let component_id = component_id.ok_or_else(|| {
            WorkerServiceError::TypeChecker(
                "component_id is required for a request that creates".to_string(),
            )
        })?;
        let component = self
            .component_service
            .get_current_by_id(component_id)
            .await?;
        if component.environment_id != environment_id {
            return Err(WorkerServiceError::TypeChecker(
                "The component does not belong to the agent's environment".to_string(),
            ));
        }
        Ok(component)
    }

    /// The target of an invocation of `operation` on the agent of `constructor`, of the
    /// deployed agent type `registered` that `component` implements. A durable agent is the
    /// keyed agent of the constructor. An ephemeral invocation runs on an instance of its own,
    /// whose ID derives from the invocation's owner key, so a retry reaches the same instance;
    /// an invocation without an idempotency key reaches a fresh instance.
    pub(crate) fn invocation_target(
        environment_id: EnvironmentId,
        registered: &RegisteredAgentType,
        component: &Component,
        constructor: &ParsedAgentKey,
        request_key: &InvocationRequestKey,
        operation: &str,
    ) -> WorkerResult<(RoutedTarget, InvocationFreshnessDisposition)> {
        match registered.agent_type.mode {
            AgentMode::Durable => Ok((
                RoutedTarget::keyed(environment_id, registered.type_id, component, constructor)?,
                InvocationFreshnessDisposition::MayExist,
            )),
            AgentMode::Ephemeral => {
                let agent_id = AgentId::ephemeral_invocation(
                    environment_id,
                    registered.type_id,
                    &request_key.owner_key(operation),
                );
                let freshness_disposition =
                    if matches!(request_key, InvocationRequestKey::Unkeyed(_)) {
                        InvocationFreshnessDisposition::KnownFresh
                    } else {
                        InvocationFreshnessDisposition::MayExist
                    };
                Ok((
                    RoutedTarget::unkeyed(agent_id, component, constructor)?,
                    freshness_disposition,
                ))
            }
        }
    }

    /// The deployed agent type `agent_type` of the environment of `component_id`, which that
    /// component must implement, with the deployed revision of the component.
    async fn implementing_component(
        &self,
        component_id: ComponentId,
        agent_type: &AgentTypeName,
    ) -> WorkerResult<(Arc<RegisteredAgentType>, Component)> {
        let current = self
            .component_service
            .get_current_by_id(component_id)
            .await?;
        let registered = self
            .agent_types
            .deployed(current.environment_id, agent_type)
            .await?
            .filter(|registered| registered.implemented_by.component_id == component_id)
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!(
                    "Agent type {agent_type} is not deployed on the component"
                ))
            })?;
        let component = self
            .component_service
            .get_revision(component_id, registered.implemented_by.component_revision)
            .await?;
        Ok((registered, component))
    }

    /// The fingerprint of the agent's current lifetime, or `None` when the agent does not exist.
    /// An internal read, such as for the target of a route's access decision, that is not itself
    /// decided.
    pub async fn current_agent_fingerprint(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
    ) -> WorkerResult<Option<AgentFingerprint>> {
        match self
            .worker_client
            .get_metadata(agent_id, environment_id, false, AuthCtx::System)
            .await
        {
            Ok(existing) => Ok(Some(existing.metadata.fingerprint)),
            Err(error) if is_agent_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The target of an invocation of `operation` from an internal caller that names the agent
    /// by the component that implements its type and by its constructor, such as an HTTP route
    /// or an MCP tool, with the agent that `binding` selects. Returns the target, the deployed
    /// revision of the component, and the freshness of the target.
    #[allow(clippy::too_many_arguments)]
    pub async fn bound_invocation_target(
        &self,
        component_id: ComponentId,
        agent_type: &AgentTypeName,
        constructor: Option<&ParsedAgentKey>,
        binding: AgentBinding,
        request_key: &InvocationRequestKey,
        operation: &str,
        auth_ctx: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(RoutedTarget, Component, InvocationFreshnessDisposition)> {
        let (registered, component) = self
            .implementing_component(component_id, agent_type)
            .await?;
        let environment_id = component.environment_id;
        let (target, freshness_disposition) = match (binding, constructor) {
            (AgentBinding::Constructor, Some(constructor)) => Self::invocation_target(
                environment_id,
                &registered,
                &component,
                constructor,
                request_key,
                operation,
            )?,
            (AgentBinding::Fresh, Some(constructor))
                if registered.agent_type.mode == AgentMode::Durable =>
            {
                (
                    RoutedTarget::unkeyed(
                        AgentId::random(registered.type_id),
                        &component,
                        constructor,
                    )?,
                    InvocationFreshnessDisposition::MayExist,
                )
            }
            (AgentBinding::Fresh, Some(constructor)) => Self::invocation_target(
                environment_id,
                &registered,
                &component,
                constructor,
                request_key,
                operation,
            )?,
            (
                AgentBinding::StreamSession {
                    route_scope,
                    session,
                },
                Some(constructor),
            ) => (
                RoutedTarget::unkeyed(
                    AgentId::durable_stream_session(
                        environment_id,
                        registered.type_id,
                        &route_scope,
                        &session,
                    ),
                    &component,
                    constructor,
                )?,
                InvocationFreshnessDisposition::MayExist,
            ),
            (AgentBinding::Id(agent_id), _) => {
                if agent_id.type_id() != Some(registered.type_id) {
                    return Err(WorkerServiceError::AgentNotFound(agent_id));
                }
                (
                    RoutedTarget::existing(agent_id, Some(agent_type.clone())),
                    InvocationFreshnessDisposition::MayExist,
                )
            }
            _ => {
                return Err(WorkerServiceError::TypeChecker(
                    "A key or fresh target requires constructor parameters".into(),
                ));
            }
        };
        self.authorize_routed(
            auth_ctx,
            &component,
            &target,
            &AgentAccess::invoke(operation),
            surface,
        )
        .await?;
        Ok((target, component, freshness_disposition))
    }

    /// A one-shot invocation from an internal caller.
    #[allow(clippy::too_many_arguments)]
    pub async fn invoke_agent(
        &self,
        environment_id: EnvironmentId,
        target: AgentTarget,
        constructor: Option<ParsedAgentKey>,
        component_id: Option<ComponentId>,
        method_name: Option<String>,
        method_parameters: Option<golem_schema::proto::golem::schema::SchemaValue>,
        mode: i32,
        schedule_at: Option<::prost_types::Timestamp>,
        request_key: InvocationRequestKey,
        invocation_context: Option<InvocationContext>,
        trusted_internal_caller: bool,
        freshness_disposition: InvocationFreshnessDisposition,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        scope_card: Option<golem_api_grpc::proto::golem::worker::EncodedScopeCard>,
        expected_fingerprint: Option<AgentFingerprint>,
        requires_own_record: bool,
        surface: Surface,
    ) -> WorkerResult<AgentInvocationOutput> {
        let (target, component) = self
            .resolve_requested_target(
                environment_id,
                target,
                constructor,
                component_id,
                trusted_internal_caller,
                expected_fingerprint,
                &auth_ctx,
                AgentAccess::invocation(mode, method_name.as_ref(), request_key_text(&request_key)),
                surface,
            )
            .await?;
        let freshness_disposition = if trusted_internal_caller {
            freshness_disposition
        } else {
            InvocationFreshnessDisposition::MayExist
        };
        self.dispatch_agent_invocation(
            &component,
            &target,
            method_name,
            method_parameters
                .map(|input| {
                    golem_common::model::agent::NativeMethodInput::capture(input, Vec::new()).map(
                        |(input, _)| golem_common::model::agent::AgentMethodInput::Native(input),
                    )
                })
                .transpose()
                .map_err(WorkerServiceError::TypeChecker)?,
            mode,
            schedule_at,
            request_key,
            None,
            invocation_context,
            freshness_disposition,
            config,
            environment_id,
            component.account_id,
            auth_ctx,
            caller,
            ancestors,
            scope_card,
            expected_fingerprint,
            requires_own_record,
        )
        .await
    }

    pub async fn lookup_agent_invocation(
        &self,
        mut start: InvocationStart,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentInvocationOutput> {
        let environment_id = start_environment_id(&start)?;
        let AgentTarget::Id(agent_id) = start_target(&start)? else {
            return Err(WorkerServiceError::TypeChecker(
                "a lookup names the agent by its ID".to_string(),
            ));
        };
        if start.idempotency_key.is_none() {
            return Err(WorkerServiceError::TypeChecker(
                "lookup requires a final invocation key".to_string(),
            ));
        }
        let invocation_id =
            parse_final_invocation_id(&start.idempotency_key.as_ref().unwrap().value)?;
        let agent = self
            .managed_agent(
                &OwnedAgentId::new(environment_id, &agent_id),
                None,
                &auth_ctx,
                &AgentAccess::on_invocation(
                    CatalogOperation::ReadInvocation,
                    invocation_id,
                    AgentPermission::Agent(AgentVerb::View, AgentResourcePattern::Any),
                ),
                surface,
            )
            .await?;
        agent.routed().apply(&mut start);
        start.mode = golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32;
        start.freshness_disposition =
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32;
        start
            .expected_callee_fingerprint
            .get_or_insert(agent.metadata.fingerprint.0.into());
        start.component_owner_account_id = Some(agent.component.account_id.into());
        start.auth_ctx = Some(auth_ctx.into());
        self.worker_client
            .invoke_agent_session_one_shot(&agent_id, start)
            .await
    }

    pub async fn invoke_agent_session(
        &self,
        mut start: InvocationStart,
        tail: InvocationRequestStream,
        trusted_internal_caller: bool,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<InvocationResponseStream> {
        let environment_id = start_environment_id(&start)?;
        let observation_only =
            start.mode() == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup;
        let raw_key = start.idempotency_key.clone().map(Into::into);
        if observation_only && raw_key.is_none() {
            return Err(WorkerServiceError::TypeChecker(
                "lookup requires a final invocation key".into(),
            ));
        }
        let request_key = start
            .request_key
            .clone()
            .map(InvocationRequestKey::try_from)
            .transpose()
            .map_err(WorkerServiceError::TypeChecker)?
            .unwrap_or_else(|| {
                InvocationRequestKey::external(
                    self.rest_idempotency_scope(&auth_ctx),
                    raw_key.as_ref(),
                )
            });
        let expected_fingerprint = start
            .expected_callee_fingerprint
            .map(|fingerprint| AgentFingerprint(fingerprint.into()));
        let component_id = start
            .component_id
            .map(ComponentId::try_from)
            .transpose()
            .map_err(WorkerServiceError::TypeChecker)?;
        let fresh_tool_owner = start
            .external_tool
            .as_ref()
            .is_some_and(|tool| tool.fresh_owner);
        let access = session_start_access(&start);
        let (target, component) = if fresh_tool_owner {
            let Some(tool) = start.external_tool.as_ref() else {
                unreachable!("a fresh owner is an external tool's");
            };
            let (target, component, command_path, final_key) = self
                .standalone_tool_target(
                    environment_id,
                    component_id,
                    &tool.tool_name,
                    &tool.command_path,
                    &request_key,
                    &access,
                    &auth_ctx,
                    surface,
                )
                .await?;
            if let Some(final_key) = final_key {
                start.idempotency_key = Some(final_key.into());
            }
            if let Some(tool) = start.external_tool.as_mut() {
                tool.command_path = command_path;
            }
            (target, component)
        } else {
            let constructor = start
                .constructor
                .clone()
                .map(ParsedAgentKey::try_from)
                .transpose()
                .map_err(WorkerServiceError::TypeChecker)?;
            self.resolve_requested_target(
                environment_id,
                start_target(&start)?,
                constructor,
                component_id,
                trusted_internal_caller,
                expected_fingerprint,
                &auth_ctx,
                access,
                surface,
            )
            .await?
        };
        let mut freshness_disposition = if observation_only || !trusted_internal_caller {
            InvocationFreshnessDisposition::MayExist
        } else if start.freshness_disposition()
            == golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh
        {
            InvocationFreshnessDisposition::KnownFresh
        } else {
            InvocationFreshnessDisposition::MayExist
        };

        if !trusted_internal_caller {
            start.captured_method_input = None;
            start.allow_streams = true;
        }
        if start.mode() == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await
            && start.method_name.is_some()
            && start.allow_streams
        {
            let config = start
                .config
                .iter()
                .cloned()
                .map(AgentConfigEntryDto::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map_err(WorkerServiceError::TypeChecker)?;
            let environment_variables = start
                .context
                .as_ref()
                .map(|context| context.env.clone())
                .unwrap_or_default();
            let fingerprint = self
                .resolve_streaming_callee_fingerprint(
                    &component,
                    &target,
                    environment_variables,
                    config,
                    auth_ctx.clone(),
                    start.context.clone(),
                    start.caller.clone().ok_or_else(|| {
                        WorkerServiceError::TypeChecker("caller is missing".to_string())
                    })?,
                    start.expected_callee_fingerprint,
                    start.clone(),
                )
                .await?;
            // The resolution created or found the incarnation, so the start names an
            // existing one, which the executor does not accept as KnownFresh.
            start.expected_callee_fingerprint = Some(fingerprint.0.into());
            freshness_disposition = InvocationFreshnessDisposition::MayExist;
        }

        target.apply(&mut start);
        start.request_key = Some(request_key.into());
        start.environment_id = Some(environment_id.into());
        start.component_owner_account_id = Some(component.account_id.into());
        start.freshness_disposition = proto_freshness_disposition(freshness_disposition);
        let request = stream::once(async move {
            InvocationRequest {
                request: Some(invocation_request::Request::Start(start)),
            }
        })
        .chain(tail);
        self.worker_client
            .invoke_agent_session(&target.agent_id, Box::pin(request))
            .await
    }

    pub async fn create_stream_session(
        &self,
        agent_id: &AgentId,
        request: CreateStreamSessionRequest,
    ) -> WorkerResult<CreateStreamSessionSuccess> {
        let auth_ctx: AuthCtx = request
            .invocation
            .as_ref()
            .ok_or_else(|| WorkerExecutorError::invalid_request("invocation not found"))?
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth_ctx
            .authorize_system_only("create authorized Durable Streams session")
            .map_err(AuthServiceError::Unauthorized)?;

        self.worker_client
            .create_stream_session(agent_id, request)
            .await
    }

    pub async fn control_export_stream(
        &self,
        agent_id: &AgentId,
        request: DurableStreamAttachmentControlRequest,
    ) -> WorkerResult<ExportStreamControlResult> {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth_ctx
            .authorize_system_only("control authorized Durable Streams export")
            .map_err(AuthServiceError::Unauthorized)?;
        self.worker_client
            .control_export_stream(agent_id, request)
            .await
    }

    pub async fn read_stream_slot(
        &self,
        agent_id: &AgentId,
        request: ReadStreamSlotRequest,
    ) -> WorkerResult<Option<ReadStreamSlotSuccess>> {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth_ctx
            .authorize_system_only("access authorized Durable Streams slot")
            .map_err(AuthServiceError::Unauthorized)?;

        self.worker_client.read_stream_slot(agent_id, request).await
    }

    pub async fn fork_stream_slot(
        &self,
        agent_id: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotRequest,
    ) -> WorkerResult<
        golem_api_grpc::proto::golem::workerexecutor::v1::fork_stream_slot_response::Result,
    > {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth_ctx
            .authorize_system_only("create authorized Durable Streams fork")
            .map_err(AuthServiceError::Unauthorized)?;
        self.worker_client.fork_stream_slot(agent_id, request).await
    }

    pub async fn append_to_stream_slot(
        &self,
        agent_id: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotResponse>
    {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth_ctx
            .authorize_system_only("append to authorized Durable Streams slot")
            .map_err(AuthServiceError::Unauthorized)?;
        self.worker_client
            .append_to_stream_slot(agent_id, request)
            .await
    }

    pub async fn invoke_public_agent_session_v1(
        &self,
        start: PublicAgentSessionStart,
        tail: InvocationRequestStream,
        auth: AuthCtx,
        _resolve_stream: impl FnMut(
            PublicStreamReference,
            Option<&SchemaType>,
        ) -> Result<SchemaValueStream, PublicSchemaValueError>,
        surface: Surface,
    ) -> Result<StartedPublicAgentSession, PublicAgentSessionStartError> {
        let app_name = ApplicationName::try_from(start.selector.application)
            .map_err(WorkerServiceError::TypeChecker)?;
        let env_name = EnvironmentName::try_from(start.selector.environment)
            .map_err(WorkerServiceError::TypeChecker)?;
        let agent_type_name = AgentTypeName(start.selector.agent_type);
        let method_name = start.selector.method;
        let idempotency_key = IdempotencyKey::new(start.idempotency_key);
        let request_key = InvocationRequestKey::external(
            self.rest_idempotency_scope(&auth),
            Some(&idempotency_key),
        );
        let resolved = self
            .agent_resolution_cache
            .resolve(&app_name, &env_name, &agent_type_name, None, &auth)
            .await
            .map_err(WorkerServiceError::from)?;
        let registered_agent_type = &resolved.registered_agent_type;
        let environment_id = resolved.environment_id;
        if environment_id != start.environment_id {
            return Err(WorkerServiceError::TypeChecker(
                "the selector names another environment than the request path".to_string(),
            )
            .into());
        }
        let component_id = registered_agent_type.implemented_by.component_id;
        let agent_type = &registered_agent_type.agent_type;
        if !start.config.is_empty()
            && (agent_type.mode == AgentMode::Durable
                || matches!(start.selector.target, PublicAgentTarget::Id { .. }))
        {
            return Err(WorkerServiceError::TypeChecker(
                "Configuration overrides are only accepted by create".to_string(),
            )
            .into());
        }
        let config =
            decode_public_agent_config(&agent_type.schema, &agent_type.config, start.config)?;
        let component_owner_account_id = registered_agent_type.implemented_by.account_id;
        let (target, component, expected_fingerprint) = match start.selector.target {
            PublicAgentTarget::Key {
                constructor_parameters,
            } => {
                let constructor_graph =
                    public_input_graph(&agent_type.schema, &agent_type.constructor.input_schema);
                let constructor_parameters = decode_public_json_schema_value(
                    &constructor_graph,
                    &constructor_graph.root,
                    &constructor_parameters,
                    PublicStreamReferencePolicy::None,
                    |_, _| unreachable!("constructor stream references are disabled by policy"),
                )?;
                let constructor_parameters = json_input_schema_value_to_typed_schema_value(
                    constructor_parameters,
                    &agent_type.schema,
                    &agent_type.constructor.input_schema,
                )
                .map_err(WorkerServiceError::TypeChecker)?;
                let component = self
                    .component_service
                    .get_revision(
                        component_id,
                        registered_agent_type.implemented_by.component_revision,
                    )
                    .await
                    .map_err(WorkerServiceError::from)?;
                let constructor =
                    ParsedAgentKey::new(agent_type_name.clone(), constructor_parameters);
                let (target, _) = Self::invocation_target(
                    environment_id,
                    registered_agent_type,
                    &component,
                    &constructor,
                    &request_key,
                    &method_name,
                )?;
                self.authorize_routed(
                    &auth,
                    &component,
                    &target,
                    &AgentAccess::invoke(&method_name),
                    surface,
                )
                .await?;
                (target, component, None)
            }
            // `resolve_requested_target` decides `invoke-agent` on the agent that the ID names.
            PublicAgentTarget::Id {
                agent_id,
                expected_fingerprint,
            } => {
                if agent_id.type_id() != Some(registered_agent_type.type_id) {
                    return Err(WorkerServiceError::AgentNotFound(agent_id).into());
                }
                let (target, component) = self
                    .resolve_requested_target(
                        environment_id,
                        AgentTarget::Id(agent_id),
                        None,
                        None,
                        false,
                        expected_fingerprint,
                        &auth,
                        AgentAccess::invoke(&method_name),
                        surface,
                    )
                    .await?;
                if target.agent_type.as_ref() != Some(&agent_type_name) {
                    return Err(WorkerServiceError::AgentNotFound(agent_id).into());
                }
                (target, component, expected_fingerprint)
            }
        };
        let invocation_component = component;
        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();
        let expected_callee_fingerprint = {
            let fingerprint = self
                .resolve_streaming_callee_fingerprint(
                    &invocation_component,
                    &target,
                    HashMap::new(),
                    config.clone(),
                    auth.clone(),
                    None,
                    caller.clone(),
                    expected_fingerprint.map(|fingerprint| fingerprint.0.into()),
                    InvocationStart {
                        method_name: Some(method_name.clone()),
                        captured_method_input: Some(
                            golem_common::serialization::serialize(
                                &golem_common::model::agent::AgentMethodInput::PublicJson(
                                    start.method_parameters.clone(),
                                ),
                            )
                            .map_err(WorkerServiceError::Internal)?,
                        ),
                        allow_streams: true,
                        ..Default::default()
                    },
                )
                .await?;
            Some(fingerprint.0.into())
        };
        // Resolution created or found this incarnation, so the start cannot be KnownFresh.
        let freshness_disposition = InvocationFreshnessDisposition::MayExist;
        let output_schema = None;
        let schema = SchemaGraph {
            defs: Default::default(),
            root: SchemaType::tuple(Vec::new()),
        };
        let component_revision = invocation_component.revision;
        let mut trusted_start = InvocationStart {
            requires_own_record: false,
            target: None,
            constructor: None,
            component_id: None,
            method_name: Some(method_name.clone()),
            input: None,
            captured_method_input: Some(
                golem_common::serialization::serialize(
                    &golem_common::model::agent::AgentMethodInput::PublicJson(
                        start.method_parameters,
                    ),
                )
                .map_err(WorkerServiceError::Internal)?,
            ),
            allow_streams: true,
            request_key: Some(request_key.into()),
            idempotency_key: Some(idempotency_key.into()),
            context: None,
            auth_ctx: Some(auth.into()),
            caller: Some(caller),
            environment_id: Some(environment_id.into()),
            config: config.into_iter().map(Into::into).collect(),
            component_owner_account_id: Some(component_owner_account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            schedule_at: None,
            freshness_disposition: proto_freshness_disposition(freshness_disposition),
            attempt_id: Some(start.attempt_id.into()),
            expected_callee_fingerprint,
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            ancestors: None,
            external_tool: None,
        };
        target.apply(&mut trusted_start);
        let initial_request = InvocationRequest {
            request: Some(invocation_request::Request::Start(trusted_start)),
        };
        let request = stream::once(std::future::ready(initial_request.clone())).chain(tail);
        let responses = self
            .worker_client
            .invoke_agent_session(&target.agent_id, Box::pin(request))
            .await?;

        Ok(StartedPublicAgentSession {
            responses,
            initial_request,
            schema,
            output_schema,
            agent_id: target.agent_id,
            standalone_tool: false,
            component_id: invocation_component.id,
            application: app_name,
            environment: env_name,
            target: SessionInvocationTarget::Method {
                agent_type: agent_type_name.0,
                method: method_name,
            },
            component_revision,
        })
    }

    pub async fn resume_public_agent_session(
        &self,
        mut resume: ResumeAttach,
        tail: InvocationRequestStream,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<InvocationResponseStream> {
        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();
        resume.caller = Some(caller);
        self.resume_agent_session(resume, tail, auth, surface).await
    }

    pub(crate) async fn selected_public_method_schema(
        &self,
        identity: &SessionAgentIdentity,
        revision: ComponentRevision,
    ) -> WorkerResult<(SchemaGraph, Option<SchemaType>)> {
        let component = self
            .component_service
            .get_revision(ComponentId(identity.component_id), revision)
            .await?;
        let SessionInvocationTarget::Method { agent_type, method } = &identity.target else {
            return Err(WorkerServiceError::Internal(
                "selected method schema requested for a tool".into(),
            ));
        };
        let agent = component
            .metadata
            .find_agent_type_by_name_ref(&AgentTypeName(agent_type.clone()))
            .ok_or_else(|| WorkerServiceError::Internal("selected agent type is missing".into()))?;
        let method = agent
            .methods
            .iter()
            .find(|candidate| &candidate.name == method)
            .ok_or_else(|| {
                WorkerServiceError::Internal("selected agent method is missing".into())
            })?;
        Ok((
            SchemaGraph {
                defs: agent.schema.defs.clone(),
                root: SchemaType::record(
                    method
                        .input_schema
                        .fields()
                        .iter()
                        .filter(|field| matches!(field.source, FieldSource::UserSupplied))
                        .map(|field| NamedFieldType {
                            name: field.name.clone(),
                            body: field.schema.clone(),
                            metadata: field.metadata.clone(),
                        })
                        .collect(),
                ),
            },
            method.output_schema.schema().cloned(),
        ))
    }

    pub async fn resume_public_agent_session_v1(
        &self,
        resume: PublicAgentSessionResume,
        tail: InvocationRequestStream,
        auth: AuthCtx,
        surface: Surface,
    ) -> Result<StartedPublicAgentSession, PublicAgentSessionStartError> {
        let app_name = ApplicationName::try_from(resume.session.application.clone())
            .map_err(WorkerServiceError::TypeChecker)?;
        let env_name = EnvironmentName::try_from(resume.session.environment.clone())
            .map_err(WorkerServiceError::TypeChecker)?;
        let SessionInvocationTarget::Method {
            agent_type,
            method: method_name,
        } = &resume.identity.target
        else {
            return self
                .resume_public_tool_session_v1(resume, tail, auth, surface)
                .await;
        };
        let agent_type_name = AgentTypeName(agent_type.clone());
        let resolved = self
            .agent_resolution_cache
            .resolve(&app_name, &env_name, &agent_type_name, None, &auth)
            .await
            .map_err(WorkerServiceError::from)?;
        let environment_id = resolved.environment_id;
        if environment_id != resume.environment_id {
            return Err(WorkerServiceError::TypeChecker(
                "the session names another environment than the request path".to_string(),
            )
            .into());
        }
        let component_id = ComponentId(resume.identity.component_id);
        let component = match resume.identity.component_revision {
            Some(revision) => self
                .component_service
                .get_revision(
                    component_id,
                    ComponentRevision::new(revision)
                        .map_err(|error| WorkerServiceError::TypeChecker(error.to_string()))?,
                )
                .await
                .map_err(WorkerServiceError::from)?,
            None => self
                .component_service
                .get_current_by_id_uncached(component_id)
                .await
                .map_err(WorkerServiceError::from)?,
        };
        let component_revision = component.revision;
        if component.environment_id != environment_id {
            return Err(WorkerServiceError::TypeChecker(
                "session token environment does not own the pinned component".to_string(),
            )
            .into());
        }
        let agent_id = resume.identity.agent_id;
        self.managed_agent(
            &OwnedAgentId::new(environment_id, &agent_id),
            None,
            &auth,
            &AgentAccess::new(
                CatalogOperation::InvokeAgent,
                Resource::Method(method_name.clone()),
                [AgentPermission::Agent(
                    AgentVerb::Invoke,
                    AgentResourcePattern::Method(AgentMethodName(method_name.clone())),
                )],
            ),
            surface,
        )
        .await?;
        let output_schema = None;
        let schema = SchemaGraph {
            defs: Default::default(),
            root: SchemaType::tuple(Vec::new()),
        };
        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();
        let trusted_resume = ResumeAttach {
            idempotency_key: Some(
                parse_final_invocation_id(&resume.session.idempotency_key)
                    .map_err(PublicAgentSessionStartError::Worker)?
                    .into(),
            ),
            agent_id: Some(agent_id.into()),
            environment_id: Some(environment_id.into()),
            attachment_id: Some(resume.session.attachment_id.into()),
            attempt_id: Some(resume.attempt_id.into()),
            expected_callee_fingerprint: Some(resume.session.callee_incarnation.into()),
            expected_epoch: resume.session.expected_attachment_generation,
            operation: resume.operation as i32,
            cursors: resume.cursors,
            auth_ctx: Some(auth.into()),
            caller: Some(caller),
        };
        let initial_request = InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(trusted_resume)),
        };
        validate_trusted_resume_request(&initial_request)?;
        let request = stream::once(std::future::ready(initial_request.clone())).chain(tail);
        let responses = self
            .worker_client
            .invoke_agent_session(&agent_id, Box::pin(request))
            .await?;

        Ok(StartedPublicAgentSession {
            responses,
            initial_request,
            schema,
            output_schema,
            agent_id,
            standalone_tool: false,
            component_id,
            application: app_name,
            environment: env_name,
            target: resume.identity.target,
            component_revision,
        })
    }

    pub async fn invoke_public_tool_session_v1(
        &self,
        start: PublicToolSessionStart,
        tail: InvocationRequestStream,
        auth: AuthCtx,
        validate_identity: impl FnOnce(&SessionAgentIdentity) -> Result<(), PublicSchemaValueError>,
        surface: Surface,
    ) -> Result<StartedPublicAgentSession, PublicAgentSessionStartError> {
        let caller = self.rest_caller(&auth);
        let request_key = InvocationRequestKey::external(
            self.rest_idempotency_scope(&auth),
            Some(&IdempotencyKey::new(start.idempotency_key.clone())),
        );
        self.invoke_internal_tool_session_v1(
            start,
            tail,
            auth,
            caller,
            request_key,
            validate_identity,
            surface,
        )
        .await
    }

    pub async fn invoke_internal_tool_session_v1(
        &self,
        start: PublicToolSessionStart,
        tail: InvocationRequestStream,
        auth: AuthCtx,
        caller: Caller,
        request_key: InvocationRequestKey,
        validate_identity: impl FnOnce(&SessionAgentIdentity) -> Result<(), PublicSchemaValueError>,
        surface: Surface,
    ) -> Result<StartedPublicAgentSession, PublicAgentSessionStartError> {
        let app_name = ApplicationName::try_from(start.application)
            .map_err(WorkerServiceError::TypeChecker)?;
        let env_name = EnvironmentName::try_from(start.environment)
            .map_err(WorkerServiceError::TypeChecker)?;
        let idempotency_key = IdempotencyKey::new(start.idempotency_key);
        let (agent_id, component_id) = match start.target {
            PublicNativeToolTarget::Agent { agent_id } => (Some(agent_id), None),
            PublicNativeToolTarget::Component { component_id } => {
                (None, Some(ComponentId(component_id)))
            }
        };
        let (
            routed,
            component,
            expected_callee_fingerprint,
            fresh_owner,
            command_path,
            final_key,
            _,
        ) = self
            .tool_target(
                start.environment_id,
                agent_id,
                component_id,
                &request_key,
                &start.tool_name,
                &start.command_path,
                AgentVerb::Invoke,
                &auth,
                surface,
            )
            .await?;
        if component.application_name != app_name || component.environment_name != env_name {
            return Err(WorkerServiceError::TypeChecker(
                "component is not deployed in the requested application and environment"
                    .to_string(),
            )
            .into());
        }
        let agent_id = routed.agent_id;
        let component_id = component.id;
        let expected_callee_fingerprint =
            expected_callee_fingerprint.map(|fingerprint| fingerprint.0.into());
        let input_schema = start.input.graph;
        let input = decode_public_json_schema_value(
            &input_schema,
            &input_schema.root,
            &start.input.value,
            PublicStreamReferencePolicy::None,
            |_, _| unreachable!("stream references are rejected by the public value codec"),
        )?;
        let input = golem_schema::proto::golem::schema::TypedSchemaValue {
            graph: Some(input_schema.clone().into()),
            value: Some(input.try_into().map_err(WorkerServiceError::TypeChecker)?),
        };
        let target = SessionInvocationTarget::ExternalTool {
            tool_name: start.tool_name.clone(),
            command_path: command_path.clone(),
        };
        let identity = SessionAgentIdentity {
            component_id: component_id.0,
            component_revision: Some(component.revision.get()),
            agent_id,
            target: target.clone(),
        };
        validate_identity(&identity)?;
        let caller: golem_api_grpc::proto::golem::component::Caller = caller.into();
        let mut trusted_start = InvocationStart {
            requires_own_record: false,
            target: None,
            constructor: None,
            component_id: None,
            method_name: None,
            captured_method_input: None,
            allow_streams: false,
            input: None,
            request_key: Some(request_key.into()),
            idempotency_key: Some(final_key.unwrap_or(idempotency_key).into()),
            context: None,
            auth_ctx: Some(auth.into()),
            caller: Some(caller),
            environment_id: Some(component.environment_id.into()),
            config: Vec::new(),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            schedule_at: None,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(start.attempt_id.into()),
            expected_callee_fingerprint,
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            ancestors: None,
            external_tool: Some(ExternalToolInvocation {
                tool_name: start.tool_name,
                command_path,
                input: Some(input),
                stdin: start.stdin,
                stdout: start.stdout,
                stderr: start.stderr,
                fresh_owner,
                expected_deployment_revision: start
                    .expected_deployment_revision
                    .map(DeploymentRevision::get),
                env_overlay: start.env_overlay.into_iter().collect(),
            }),
        };
        routed.apply(&mut trusted_start);
        let initial_request = InvocationRequest {
            request: Some(invocation_request::Request::Start(trusted_start)),
        };
        let request = stream::once(std::future::ready(initial_request.clone())).chain(tail);
        let responses = self
            .worker_client
            .invoke_agent_session(&agent_id, Box::pin(request))
            .await?;
        Ok(StartedPublicAgentSession {
            responses,
            initial_request,
            schema: input_schema,
            output_schema: None,
            agent_id,
            standalone_tool: fresh_owner && agent_id.type_id().is_some(),
            component_id,
            application: app_name,
            environment: env_name,
            target,
            component_revision: component.revision,
        })
    }

    async fn resume_public_tool_session_v1(
        &self,
        resume: PublicAgentSessionResume,
        tail: InvocationRequestStream,
        auth: AuthCtx,
        surface: Surface,
    ) -> Result<StartedPublicAgentSession, PublicAgentSessionStartError> {
        let app_name = ApplicationName::try_from(resume.session.application.clone())
            .map_err(WorkerServiceError::TypeChecker)?;
        let env_name = EnvironmentName::try_from(resume.session.environment.clone())
            .map_err(WorkerServiceError::TypeChecker)?;
        let component_id = ComponentId(resume.identity.component_id);
        let component_revision =
            ComponentRevision::new(resume.identity.component_revision.ok_or_else(|| {
                WorkerServiceError::TypeChecker("tool session has no selected revision".into())
            })?)
            .map_err(|error| WorkerServiceError::TypeChecker(error.to_string()))?;
        let current_component = self
            .component_service
            .get_current_by_id_uncached(component_id)
            .await
            .map_err(WorkerServiceError::from)?;
        if current_component.application_name != app_name
            || current_component.environment_name != env_name
        {
            return Err(WorkerServiceError::TypeChecker(
                "session target is no longer deployed in the requested environment".to_string(),
            )
            .into());
        }
        let component = self
            .component_service
            .get_revision(component_id, component_revision)
            .await
            .map_err(WorkerServiceError::from)?;
        if component.application_name != app_name
            || component.environment_name != env_name
            || component.environment_id != resume.environment_id
        {
            return Err(WorkerServiceError::TypeChecker(
                "session token environment does not own the pinned component".to_string(),
            )
            .into());
        }
        let agent_id = resume.identity.agent_id;
        let agent = self
            .managed_agent(
                &OwnedAgentId::new(component.environment_id, &agent_id),
                None,
                &auth,
                &AgentAccess::unclassified([AgentPermission::Agent(
                    AgentVerb::Invoke,
                    AgentResourcePattern::Any,
                )]),
                surface,
            )
            .await?;
        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();
        let trusted_resume = ResumeAttach {
            idempotency_key: Some(
                parse_final_invocation_id(&resume.session.idempotency_key)
                    .map_err(PublicAgentSessionStartError::Worker)?
                    .into(),
            ),
            agent_id: Some(agent_id.into()),
            environment_id: Some(component.environment_id.into()),
            attachment_id: Some(resume.session.attachment_id.into()),
            attempt_id: Some(resume.attempt_id.into()),
            expected_callee_fingerprint: Some(resume.session.callee_incarnation.into()),
            expected_epoch: resume.session.expected_attachment_generation,
            operation: resume.operation as i32,
            cursors: resume.cursors,
            auth_ctx: Some(auth.into()),
            caller: Some(caller),
        };
        let initial_request = InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(trusted_resume)),
        };
        validate_trusted_resume_request(&initial_request)?;
        let request = stream::once(std::future::ready(initial_request.clone())).chain(tail);
        let responses = self
            .worker_client
            .invoke_agent_session(&agent_id, Box::pin(request))
            .await?;
        Ok(StartedPublicAgentSession {
            responses,
            initial_request,
            schema: SchemaGraph::empty(),
            output_schema: None,
            agent_id,
            standalone_tool: agent.metadata.owner_kind == OwnerKind::StandaloneTool,
            component_id,
            application: app_name,
            environment: env_name,
            target: resume.identity.target,
            component_revision,
        })
    }

    pub async fn resume_agent_session(
        &self,
        mut resume: ResumeAttach,
        tail: InvocationRequestStream,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<InvocationResponseStream> {
        let agent_id: AgentId = resume
            .agent_id
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker("resume agent_id not found".to_string())
            })?
            .try_into()
            .map_err(WorkerServiceError::TypeChecker)?;
        let environment_id: EnvironmentId = resume
            .environment_id
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker("resume environment_id not found".to_string())
            })?
            .try_into()
            .map_err(WorkerServiceError::TypeChecker)?;
        self.managed_agent(
            &OwnedAgentId::new(environment_id, &agent_id),
            None,
            &auth,
            &AgentAccess::unclassified([AgentPermission::Agent(
                AgentVerb::Invoke,
                AgentResourcePattern::Any,
            )]),
            surface,
        )
        .await?;
        resume.auth_ctx = Some(auth.into());
        let request = stream::once(async move {
            InvocationRequest {
                request: Some(invocation_request::Request::ResumeAttach(resume)),
            }
        })
        .chain(tail);
        self.worker_client
            .invoke_agent_session(&agent_id, Box::pin(request))
            .await
    }

    /// Dispatches one-shot work without choosing its execution schema. The caller authorizes
    /// the request; the loaded executor validates the selected method and input.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_agent_invocation(
        &self,
        _component: &Component,
        target: &RoutedTarget,
        method_name: Option<String>,
        method_parameters: Option<golem_common::model::agent::AgentMethodInput>,
        mode: i32,
        schedule_at: Option<::prost_types::Timestamp>,
        request_key: InvocationRequestKey,
        supplied_key: Option<IdempotencyKey>,
        invocation_context: Option<InvocationContext>,
        freshness_disposition: InvocationFreshnessDisposition,
        config: Vec<AgentConfigEntryDto>,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        scope_card: Option<golem_api_grpc::proto::golem::worker::EncodedScopeCard>,
        expected_fingerprint: Option<AgentFingerprint>,
        requires_own_record: bool,
    ) -> WorkerResult<AgentInvocationOutput> {
        let observation_only =
            mode == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32;
        if observation_only && matches!(request_key, InvocationRequestKey::Unkeyed(_)) {
            return Err(WorkerServiceError::TypeChecker(
                "lookup requires a final invocation key".to_string(),
            ));
        }
        let freshness_disposition = if observation_only || expected_fingerprint.is_some() {
            InvocationFreshnessDisposition::MayExist
        } else {
            freshness_disposition
        };

        if !observation_only && (method_name.is_none() || method_parameters.is_none()) {
            return Err(WorkerServiceError::TypeChecker(
                "method_name and method_parameters are required for non-lookup invocations".into(),
            ));
        }

        let mut output = self
            .worker_client
            .invoke_agent(
                target,
                method_name,
                method_parameters,
                mode,
                schedule_at,
                request_key,
                supplied_key,
                invocation_context,
                freshness_disposition,
                config,
                environment_id,
                account_id,
                auth_ctx,
                caller,
                ancestors,
                scope_card,
                expected_fingerprint,
                requires_own_record,
            )
            .await?;
        output.agent_id.get_or_insert(target.agent_id);
        Ok(output)
    }

    /// The constructor of an agent of the deployed type, from the parameters of a REST request.
    fn rest_constructor(
        registered: &RegisteredAgentType,
        parameters: ExternalSchemaValue,
    ) -> WorkerResult<ParsedAgentKey> {
        let agent_type = &registered.agent_type;
        let parameters = json_input_schema_value_to_typed_schema_value(
            parameters.into_inner(),
            &agent_type.schema,
            &agent_type.constructor.input_schema,
        )
        .map_err(|err| {
            WorkerServiceError::TypeChecker(format!(
                "Agent constructor parameters type error: {err}"
            ))
        })?;
        Ok(ParsedAgentKey::new(
            agent_type.type_name.clone(),
            parameters,
        ))
    }

    /// Creates an unkeyed agent for an authenticated mount using the shared REST create policy.
    /// `caller` is the caller of the route's verified session, and it is the scope of the
    /// idempotency key: the retry of a signed-in caller reaches the agent that its first attempt
    /// made. An anonymous caller has no scope, so its key is ignored.
    pub(crate) async fn create_mounted_agent(
        &self,
        component_id: ComponentId,
        environment_id: EnvironmentId,
        agent_type: &AgentTypeName,
        request: CreateAgentRequest,
        idempotency_key: Option<IdempotencyKey>,
        caller: Caller,
        surface: Surface,
    ) -> WorkerResult<AgentReference> {
        if request.keyed {
            return Err(WorkerServiceError::TypeChecker(
                "HTTP create routes require an unkeyed create".into(),
            ));
        }
        let (registered, component) = self
            .implementing_component(component_id, agent_type)
            .await?;
        if component.environment_id != environment_id {
            return Err(WorkerServiceError::TypeChecker(
                "The component does not belong to the route's environment".into(),
            ));
        }
        let scope = IdempotencyScope::of(&caller);
        self.create_resolved_agent(
            &registered,
            &component,
            request,
            idempotency_key,
            scope,
            AuthCtx::System,
            caller,
            surface,
        )
        .await
    }

    /// REST create of an agent of a durable type. A keyed create makes the keyed agent of the
    /// parameters and fails with a conflict when that key is current. A create without a key
    /// makes an agent at a new ID;
    /// with an idempotency key from a caller with a caller scope, the ID derives from the scope
    /// and the key, so a retry reaches the agent the first attempt made.
    pub async fn create_agent_rest(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
        request: CreateAgentRequest,
        idempotency_key: Option<IdempotencyKey>,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentReference> {
        let (registered, component) = self
            .deployed_agent_type(environment_id, agent_type_name, &auth, surface)
            .await?;
        let caller = self.rest_caller(&auth);
        let scope = self.rest_idempotency_scope(&auth);
        self.create_resolved_agent(
            &registered,
            &component,
            request,
            idempotency_key,
            scope,
            auth,
            caller,
            surface,
        )
        .await
    }

    async fn create_resolved_agent(
        &self,
        registered: &RegisteredAgentType,
        component: &Component,
        request: CreateAgentRequest,
        idempotency_key: Option<IdempotencyKey>,
        scope: Option<IdempotencyScope>,
        auth: AuthCtx,
        caller: Caller,
        surface: Surface,
    ) -> WorkerResult<AgentReference> {
        let environment_id = component.environment_id;
        if registered.agent_type.mode == AgentMode::Ephemeral {
            return Err(WorkerServiceError::TypeChecker(format!(
                "Create needs a durable agent type, and {} is ephemeral",
                registered.agent_type.type_name
            )));
        }
        let constructor = Self::rest_constructor(registered, request.parameters)?;
        let request_key = InvocationRequestKey::external(scope, idempotency_key.as_ref());
        let target = if request.keyed {
            RoutedTarget::keyed(environment_id, registered.type_id, component, &constructor)?
        } else {
            let agent_id = match &request_key {
                InvocationRequestKey::External { scope, key } => {
                    AgentId::idempotent_create(environment_id, registered.type_id, scope, key)
                }
                _ => AgentId::random(registered.type_id),
            };
            RoutedTarget::unkeyed(agent_id, component, &constructor)?
        };

        let (agent_id, _, agent_fingerprint) = self
            .create(
                &target,
                component,
                request.env,
                request.config,
                false,
                auth,
                None,
                caller.into(),
                None,
                Some(request_key.owner_key("create")),
                AgentAccess::create_agent(AgentResourcePattern::Any),
                surface,
            )
            .await?;

        Ok(AgentReference {
            agent_id,
            agent_fingerprint,
        })
    }

    /// REST upsert: the keyed agent of the parameters, created when it is missing.
    pub async fn upsert_agent_rest(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
        request: AgentKeyRequest,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentReference> {
        let (registered, component) = self
            .deployed_agent_type(environment_id, agent_type_name, &auth, surface)
            .await?;
        if registered.agent_type.mode == AgentMode::Ephemeral {
            return Err(WorkerServiceError::TypeChecker(
                "An ephemeral agent has no key".to_string(),
            ));
        }
        let constructor = Self::rest_constructor(&registered, request.parameters)?;
        let target =
            RoutedTarget::keyed(environment_id, registered.type_id, &component, &constructor)?;

        let caller = self.rest_caller(&auth).into();
        let (agent_id, _, agent_fingerprint) = self
            .create(
                &target,
                &component,
                HashMap::new(),
                Vec::new(),
                true,
                auth,
                None,
                caller,
                None,
                None,
                AgentAccess::upsert_agent(),
                surface,
            )
            .await?;

        Ok(AgentReference {
            agent_id,
            agent_fingerprint,
        })
    }

    /// REST lookup: the keyed agent of the parameters, which this never creates. An occupied
    /// address with another key returns a collision after authorization.
    pub async fn lookup_agent_rest(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
        request: AgentKeyRequest,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentReference> {
        let mut retained = self
            .retained_agent_types(
                environment_id,
                agent_type_name,
                &auth,
                TypeQuestion::Lookup(surface),
            )
            .await?;
        let (registered, component) = match self
            .agent_types
            .deployed(environment_id, agent_type_name)
            .await?
        {
            Some(registered) => {
                let component = self
                    .component_service
                    .get_revision(
                        registered.implemented_by.component_id,
                        registered.implemented_by.component_revision,
                    )
                    .await?;
                (registered.as_ref().clone(), component)
            }
            None => retained.remove(0),
        };
        if registered.agent_type.mode == AgentMode::Ephemeral {
            return Err(WorkerServiceError::TypeChecker(
                "An ephemeral agent has no key".to_string(),
            ));
        }
        let constructor = Self::rest_constructor(&registered, request.parameters)?;
        let key = constructor
            .canonical_key(&component.metadata)
            .map_err(WorkerServiceError::TypeChecker)?;
        let agent_id = AgentId::keyed(environment_id, registered.type_id, &key);
        let agent = self
            .managed_agent(
                &OwnedAgentId::new(environment_id, &agent_id),
                None,
                &auth,
                &AgentAccess::agent(
                    CatalogOperation::ViewAgent,
                    AgentVerb::View,
                    AgentResourcePattern::Empty,
                ),
                surface,
            )
            .await?;
        if agent.metadata.canonical_key.as_deref() != Some(key.to_string().as_str()) {
            return Err(WorkerExecutorError::AgentKeyCollision {
                agent_id,
                requested_key: key.to_string(),
            }
            .into());
        }
        Ok(AgentReference {
            agent_id,
            agent_fingerprint: agent.metadata.fingerprint,
        })
    }

    /// The target of a tool call: an existing agent, or a fresh owner on a component of the
    /// environment. Returns the target, the component, the expected fingerprint of an
    /// existing agent, whether the owner is fresh, and the canonical form of the command path,
    /// from which the invocation ID and a fresh owner's agent ID are derived, the final key,
    /// and the validated tool name.
    #[allow(clippy::too_many_arguments)]
    async fn tool_target(
        &self,
        environment_id: EnvironmentId,
        agent_id: Option<AgentId>,
        component_id: Option<ComponentId>,
        request_key: &InvocationRequestKey,
        tool_name: &str,
        command_path: &[String],
        verb: AgentVerb,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(
        RoutedTarget,
        Component,
        Option<AgentFingerprint>,
        bool,
        Vec<String>,
        Option<IdempotencyKey>,
        ToolName,
    )> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        match (agent_id, component_id) {
            (Some(agent_id), None) => {
                self.require_agent_address(
                    &OwnedAgentId::new(environment_id, &agent_id),
                    auth,
                    verb,
                    AgentResourcePattern::Any,
                    surface,
                )
                .await?;
                let agent = self
                    .managed_agent(
                        &OwnedAgentId::new(environment_id, &agent_id),
                        None,
                        auth,
                        &tool_access(
                            verb == AgentVerb::View,
                            request_key_text(request_key),
                            verb,
                            tool_name,
                            command_path,
                        ),
                        surface,
                    )
                    .await?;
                if agent.metadata.owner_kind != OwnerKind::ComponentAgent {
                    return Err(WorkerServiceError::TypeChecker(
                        "existing external-tool target is not a real component agent".to_string(),
                    ));
                }
                let owner = match (&agent.metadata.owner_kind, &agent.metadata.agent_type_name) {
                    (OwnerKind::ComponentAgent, Some(agent_type_name)) => {
                        ToolBindingOwner::AgentType {
                            agent_type_name: agent_type_name.clone(),
                        }
                    }
                    _ => ToolBindingOwner::ComponentBaseline {
                        component_id: agent.component.id,
                    },
                };
                let command_path = self
                    .canonical_tool_command_path(
                        &agent.component,
                        &owner,
                        tool_name,
                        command_path,
                        auth,
                    )
                    .await?;
                let fingerprint = agent.metadata.fingerprint;
                Ok((
                    agent.routed(),
                    agent.component,
                    Some(fingerprint),
                    false,
                    command_path,
                    None,
                    name,
                ))
            }
            (None, Some(component_id)) => {
                let (target, component, command_path, final_key) = self
                    .standalone_tool_target(
                        environment_id,
                        Some(component_id),
                        tool_name,
                        command_path,
                        request_key,
                        &AgentAccess::new(
                            CatalogOperation::InvokeTool,
                            Resource::None,
                            [AgentPermission::Agent(verb, AgentResourcePattern::Any)],
                        ),
                        auth,
                        surface,
                    )
                    .await?;
                Ok((target, component, None, true, command_path, final_key, name))
            }
            _ => Err(WorkerServiceError::TypeChecker(
                "exactly one of agent_id and component_id is required".to_string(),
            )),
        }
    }

    pub async fn invoke_tool_rest(
        &self,
        environment_id: EnvironmentId,
        request: NativeToolInvocationRequest,
        idempotency_key: Option<IdempotencyKey>,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<NativeToolInvocationResponse> {
        if request.input.is_none() {
            return Err(WorkerServiceError::TypeChecker(
                "external tool input is required".to_string(),
            ));
        }
        validate_env_overlay(&request.env_overlay).map_err(WorkerServiceError::TypeChecker)?;
        if request.schedule_at.is_some()
            && !matches!(request.mode, NativeToolInvocationMode::Schedule)
        {
            return Err(WorkerServiceError::TypeChecker(
                "schedule_at requires schedule mode".to_string(),
            ));
        }
        let request_key = InvocationRequestKey::external(
            self.rest_idempotency_scope(&auth),
            idempotency_key.as_ref(),
        );
        let proto_mode = match request.mode {
            NativeToolInvocationMode::Await => {
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32
            }
            NativeToolInvocationMode::Schedule => {
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32
            }
        };
        let (
            target,
            component,
            expected_callee_fingerprint,
            fresh_owner,
            command_path,
            final_key,
            name,
        ) = self
            .tool_target(
                environment_id,
                request.agent_id,
                request.component_id,
                &request_key,
                &request.tool_name,
                &request.command_path,
                agent_verb_for_invocation_mode(proto_mode),
                &auth,
                surface,
            )
            .await?;

        let input = request
            .input
            .map(|input| input.into_inner().try_into())
            .transpose()
            .map_err(|error| {
                WorkerServiceError::TypeChecker(format!(
                    "external tool input cannot cross the worker boundary: {error}"
                ))
            })?;
        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();
        let mut start = InvocationStart {
            requires_own_record: false,
            target: None,
            constructor: None,
            component_id: None,
            method_name: None,
            captured_method_input: None,
            allow_streams: false,
            input: None,
            request_key: Some(request_key.into()),
            idempotency_key: final_key.or(idempotency_key).map(Into::into),
            context: None,
            auth_ctx: Some(auth.into()),
            caller: Some(caller),
            environment_id: Some(environment_id.into()),
            config: Vec::new(),
            component_owner_account_id: Some(component.account_id.into()),
            mode: proto_mode,
            schedule_at: request.schedule_at.map(|at| ::prost_types::Timestamp {
                seconds: at.0.as_nanosecond().div_euclid(1_000_000_000) as i64,
                nanos: at.0.as_nanosecond().rem_euclid(1_000_000_000) as i32,
            }),
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: expected_callee_fingerprint
                .map(|fingerprint| fingerprint.0.into()),
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            ancestors: None,
            external_tool: Some(ExternalToolInvocation {
                tool_name: request.tool_name,
                command_path,
                input,
                stdin: false,
                stdout: false,
                stderr: false,
                fresh_owner,
                expected_deployment_revision: None,
                env_overlay: request.env_overlay.into_iter().collect(),
            }),
        };
        target.apply(&mut start);
        let public_tool = (fresh_owner && target.agent_id.type_id().is_some()).then_some(name);
        let mut output = self
            .worker_client
            .invoke_agent_session_one_shot(&target.agent_id, start)
            .await
            .map_err(|error| match (error, public_tool.as_ref()) {
                (
                    WorkerServiceError::AcceptedInvocation {
                        mut accepted,
                        source,
                    },
                    Some(name),
                ) => {
                    accepted.id = golem_common::model::OwnedInvocationId::new(
                        golem_common::model::InvocationOwner::Tool(name.clone()),
                        accepted.id.id(),
                    );
                    WorkerServiceError::AcceptedInvocation { accepted, source }
                }
                (error, _) => error,
            })?;
        let response_agent_id = output.agent_id.take().unwrap_or(target.agent_id);
        let response_key = output
            .idempotency_key
            .take()
            .ok_or_else(|| WorkerServiceError::Internal("Missing idempotency key".to_string()))?;
        let result = match output.result {
            golem_common::model::AgentInvocationResult::ExternalTool { result } => {
                Some(native_tool_result(result)?)
            }
            _ if proto_mode
                != golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32 =>
            {
                None
            }
            _ => {
                return Err(WorkerServiceError::Internal(
                    "native external-tool invocation returned a non-tool result".to_string(),
                ));
            }
        };
        Ok(NativeToolInvocationResponse {
            invocation_id: match public_tool {
                Some(tool) => format!("{tool}.{response_key}"),
                None => {
                    golem_common::model::OwnedInvocationId::new(response_agent_id, response_key)
                        .to_string()
                }
            },
            agent_id: response_agent_id,
            idempotency_key: response_key,
            result,
            status: output.invocation_status,
            component_revision: output.component_revision,
            agent_fingerprint: output.agent_fingerprint,
            oplog_index: output.oplog_index,
        })
    }

    pub async fn describe_tool_rest(
        &self,
        environment_id: EnvironmentId,
        request: NativeToolDescribeRequest,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<NativeToolDefinition> {
        // A tool name that is not valid names no tool, so the request is refused before any
        // check, and reveals nothing.
        let tool_name = ToolName::try_from(request.tool_name.as_str())
            .map_err(WorkerServiceError::TypeChecker)?;
        let (component, owner) = match (request.agent_id, request.component_id) {
            (Some(agent_id), None) => {
                self.require_agent_address(
                    &OwnedAgentId::new(environment_id, &agent_id),
                    &auth,
                    AgentVerb::View,
                    AgentResourcePattern::Any,
                    surface,
                )
                .await?;
                let agent = self
                    .managed_agent(
                        &OwnedAgentId::new(environment_id, &agent_id),
                        None,
                        &auth,
                        &AgentAccess::hosted_tool(tool_name.clone()),
                        surface,
                    )
                    .await?;
                let agent_type_name =
                    match (&agent.metadata.owner_kind, &agent.metadata.agent_type_name) {
                        (OwnerKind::ComponentAgent, Some(agent_type_name)) => {
                            agent_type_name.clone()
                        }
                        _ => {
                            return Err(WorkerServiceError::TypeChecker(
                                "existing external-tool target is not a real component agent"
                                    .to_string(),
                            ));
                        }
                    };
                (
                    agent.component,
                    ToolBindingOwner::AgentType { agent_type_name },
                )
            }
            (None, Some(component_id)) => {
                let component = self
                    .creating_component(environment_id, Some(component_id))
                    .await?;
                self.authorize_component_tool(&auth, &component, &tool_name, surface)
                    .await?;
                (
                    component,
                    ToolBindingOwner::ComponentBaseline { component_id },
                )
            }
            _ => {
                return Err(WorkerServiceError::TypeChecker(
                    "exactly one of agent_id and component_id is required".to_string(),
                ));
            }
        };
        let (definition, deployment_revision) = self
            .effective_tool_definition(&component, &owner, tool_name.as_str(), &auth)
            .await?;
        Ok(NativeToolDefinition {
            definition,
            component_revision: component.revision,
            deployment_revision,
        })
    }

    /// Decides the description of a tool of `component`'s environment by name: `tool : view` on
    /// the tool, which today's `view : *` on every agent of the component answers.
    async fn authorize_component_tool(
        &self,
        auth: &AuthCtx,
        component: &Component,
        tool_name: &ToolName,
        surface: Surface,
    ) -> WorkerResult<()> {
        let check = component_agents_check(component, AgentVerb::View, AgentResourcePattern::Any);
        let operation = Operation::single(
            CatalogOperation::ViewTool,
            Resource::None,
            DecisionTarget::Tool(ToolTarget {
                environment_id: component.environment_id,
                tool_name: tool_name.clone(),
            }),
        )
        .map_err(|error| WorkerServiceError::Internal(error.to_string()))?;
        self.decide_with(
            &self.audit,
            auth,
            self.entry_request(auth, operation),
            vec![vec![check].into()],
            surface,
        )
        .await
        .map_err(AuthServiceError::Unauthorized)?;
        Ok(())
    }

    /// The definition of the tool named `tool_name` as `owner` of `component` sees it, with the
    /// deployment revision that selected it.
    async fn effective_tool_definition(
        &self,
        component: &Component,
        owner: &ToolBindingOwner,
        tool_name: &str,
        auth: &AuthCtx,
    ) -> WorkerResult<(golem_common::schema::tool::Tool, DeploymentRevision)> {
        let state = self
            .component_service
            .get_tool_deployment_state(component.environment_id, component.id, component.revision)
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(
                    "no tool deployment is active for the target".to_string(),
                )
            })?;
        let tool_name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        let Some(registered) = state.registered_tools.get(&tool_name) else {
            if !state.mcp_imports.is_empty() {
                self.agent_types
                    .authorize_environment(component.environment_id, auth)
                    .await?;
            }
            for index in 0..state.mcp_imports.len() {
                let source = golem_common::model::mcp_import::McpImportSource {
                    environment_id: component.environment_id,
                    deployment_revision: state.deployment_revision,
                    import_index: index.try_into().map_err(|_| {
                        WorkerServiceError::TypeChecker("too many MCP imports".into())
                    })?,
                    upstream_tool_name: String::new(),
                };
                let observation = self
                    .component_service
                    .resolve_mcp_import(&source, auth)
                    .await?;
                if let Some(tool) = observation
                    .tools
                    .into_iter()
                    .find(|tool| tool.definition.name() == Some(tool_name.as_str()))
                {
                    let activation =
                        golem_service_base::model::mcp_import::tool_activation_from_mcp(
                            source,
                            observation.protocol_version,
                            tool,
                            &state,
                            component,
                            owner,
                        )
                        .map_err(WorkerServiceError::TypeChecker)?;
                    let definition = activation
                        .middleware_chain
                        .map(|chain| chain.effective_definition)
                        .unwrap_or(activation.registered_tool.definition);
                    return Ok((definition, state.deployment_revision));
                }
            }
            return Err(WorkerServiceError::TypeChecker(format!(
                "tool '{tool_name}' is not registered"
            )));
        };
        if !state
            .tool_bindings
            .get(owner)
            .is_some_and(|bindings| bindings.contains_key(&tool_name))
        {
            return Err(WorkerServiceError::TypeChecker(format!(
                "tool '{tool_name}' is not bound to the target owner"
            )));
        }
        let definition = state
            .tool_middleware_chains
            .get(owner)
            .and_then(|chains| chains.get(&tool_name))
            .map(|chain| chain.effective_definition.clone())
            .unwrap_or_else(|| registered.registration.definition.clone());
        Ok((definition, state.deployment_revision))
    }

    async fn require_agent_address(
        &self,
        id: &OwnedAgentId,
        auth: &AuthCtx,
        verb: AgentVerb,
        resource: AgentResourcePattern,
        surface: Surface,
    ) -> WorkerResult<()> {
        if self
            .agent_types
            .is_agent_address(id.environment_id, id.agent_id)
            .await?
        {
            return Ok(());
        }
        let access = AgentAccess::unclassified([AgentPermission::Agent(verb, resource)]);
        match self
            .worker_client
            .get_metadata(&id.agent_id, id.environment_id, false, auth.clone())
            .await
        {
            Ok(existing) => {
                let component = self
                    .component_service
                    .get_revision(existing.component_id, existing.metadata.component_revision)
                    .await?;
                let agent = ManagedAgent {
                    agent_id: id.clone(),
                    component,
                    metadata: existing.metadata,
                    state_oplog_index: existing.state_oplog_index,
                    requester: access.requester(auth, &self.golem_issuer.to_string()),
                };
                self.authorize_managed(&agent, auth, &access, surface)
                    .await?;
            }
            Err(error) if is_agent_not_found(&error) => {
                self.authorize_missing(id, auth, &access, surface).await?;
                // No Create entry exists against which to authorize the non-agent address.
                if !auth.is_system() {
                    return Err(access.denied(id.agent_id));
                }
            }
            Err(error) => return Err(error),
        }
        Err(WorkerExecutorError::NotAnAgent {
            agent_id: id.agent_id,
        }
        .into())
    }

    #[allow(clippy::too_many_arguments)]
    async fn standalone_tool_target(
        &self,
        environment_id: EnvironmentId,
        component_id: Option<ComponentId>,
        tool_name: &str,
        command_path: &[String],
        request_key: &InvocationRequestKey,
        access: &AgentAccess,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(RoutedTarget, Component, Vec<String>, Option<IdempotencyKey>)> {
        let component_id = component_id.ok_or_else(|| {
            WorkerServiceError::TypeChecker("component_id is required for a standalone tool".into())
        })?;
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        // The root has no aliases. Named retries use the current presentation, not the
        // retained activation: an old canonical spelling may now name another command.
        let retained_path = if command_path.is_empty() {
            Some(Vec::new())
        } else {
            let component = self
                .creating_component(environment_id, Some(component_id))
                .await?;
            let state = self
                .component_service
                .get_tool_deployment_state(environment_id, component_id, component.revision)
                .await?;
            if let Some(state) = state {
                let owner = ToolBindingOwner::ComponentBaseline { component_id };
                let registrations = state
                    .registered_tool_middlewares
                    .values()
                    .cloned()
                    .collect::<Vec<_>>();
                let definition = if let Some(registered) = state.registered_tools.get(&name) {
                    if !state
                        .tool_bindings
                        .get(&owner)
                        .is_some_and(|bindings| bindings.contains_key(&name))
                    {
                        return Err(WorkerServiceError::TypeChecker(format!(
                            "tool '{name}' is not bound to the target owner"
                        )));
                    }
                    Some(
                        state
                            .tool_middleware_chains
                            .get(&owner)
                            .and_then(|chains| chains.get(&name))
                            .map(|chain| &chain.effective_definition)
                            .unwrap_or(&registered.registration.definition),
                    )
                } else if !state.mcp_imports.is_empty() {
                    let configuration = &state.tool_middleware_configuration;
                    golem_common::model::tool_middleware::compile::tool_middleware_command_presentation(
                        &registrations,
                        &configuration.universal,
                        configuration.environment_bindings.get(&name),
                        None,
                    )
                    .map_err(WorkerServiceError::TypeChecker)?
                } else {
                    None
                };
                definition.and_then(|definition| definition.canonical_command_path(command_path))
            } else {
                None
            }
        };
        if let Some(command_path) = retained_path
            && let Some(type_id) = self.agent_types.tool_type_id(environment_id, &name).await?
        {
            let (owner, final_key) = Self::standalone_tool_identity(
                environment_id,
                type_id,
                &name,
                &command_path,
                request_key,
            );
            // Authorize the candidate owner against its pinned binding component before the
            // metadata probe, so a denied caller never reaches the executor and a probe failure
            // cannot hide the denial.
            let component = self
                .creating_component(environment_id, Some(component_id))
                .await?;
            self.authorize_fresh_tool_owner(
                auth,
                &component,
                owner,
                tool_name,
                &command_path,
                access,
                surface,
            )
            .await?;
            match self
                .worker_client
                .get_metadata(&owner, environment_id, false, auth.clone())
                .await
            {
                Ok(existing) => {
                    let pinned_revision = component.revision;
                    let component = self
                        .component_service
                        .get_revision(existing.component_id, existing.metadata.component_revision)
                        .await?;
                    let agent = ManagedAgent {
                        agent_id: OwnedAgentId::new(environment_id, &owner),
                        component,
                        metadata: existing.metadata,
                        state_oplog_index: existing.state_oplog_index,
                        requester: access.requester(auth, &self.golem_issuer.to_string()),
                    };
                    if agent.metadata.owner_kind != OwnerKind::StandaloneTool
                        || agent.component.id != component_id
                    {
                        return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                            agent_id: owner,
                        }
                        .into());
                    }
                    // The retained owner keeps the revision it started with; authorize that
                    // revision too when it differs from the current binding component.
                    if agent.component.revision != pinned_revision {
                        self.authorize_fresh_tool_owner(
                            auth,
                            &agent.component,
                            owner,
                            tool_name,
                            &command_path,
                            access,
                            surface,
                        )
                        .await?;
                    }
                    return Ok((
                        RoutedTarget::fresh_tool_owner(owner, component_id),
                        agent.component,
                        command_path,
                        final_key,
                    ));
                }
                Err(error) if is_agent_not_found(&error) => {
                    // The candidate's canonical path already determines its identity. It was
                    // authorized before discovery; validate that the current tool exposes it.
                    let command_path = self
                        .canonical_tool_command_path(
                            &component,
                            &ToolBindingOwner::ComponentBaseline { component_id },
                            tool_name,
                            &command_path,
                            auth,
                        )
                        .await?;
                    return Ok((
                        RoutedTarget::fresh_tool_owner(owner, component_id),
                        component,
                        command_path,
                        final_key,
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        let component = self
            .creating_component(environment_id, Some(component_id))
            .await?;
        let command_path = self
            .canonical_tool_command_path(
                &component,
                &ToolBindingOwner::ComponentBaseline { component_id },
                tool_name,
                command_path,
                auth,
            )
            .await?;
        let retained = self.agent_types.tool_type_id(environment_id, &name).await?;
        let allocation = match retained {
            Some(type_id) => {
                golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation::Allowed(
                    type_id,
                )
            }
            None if access.is_lookup() => {
                return Err(WorkerServiceError::TypeChecker(format!(
                    "tool '{name}' is not registered"
                )));
            }
            None => {
                self.agent_types
                    .allocate_imported_tool_type_id(
                        &golem_service_base::model::auth::tool_invocation::ImportedToolInvocation {
                            environment_id,
                            component_id,
                            component_revision: component.revision,
                            tool_name: name.clone(),
                            command_path: command_path.clone(),
                            unique: StandaloneToolInvocation::for_request(
                                environment_id,
                                &name,
                                &command_path,
                                request_key,
                            ),
                            method_name: access.tool_invocation_method_name()?.map(str::to_string),
                        },
                        auth,
                    )
                    .await?
            }
        };
        use golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation;
        let (ToolTypeIdAllocation::Allowed(type_id) | ToolTypeIdAllocation::Denied(type_id)) =
            allocation;
        let (owner, final_key) = Self::standalone_tool_identity(
            environment_id,
            type_id,
            &name,
            &command_path,
            request_key,
        );
        let target = RoutedTarget::fresh_tool_owner(owner, component_id);
        self.authorize_fresh_tool_owner(
            auth,
            &component,
            owner,
            tool_name,
            &command_path,
            access,
            surface,
        )
        .await?;
        if matches!(allocation, ToolTypeIdAllocation::Denied(_)) {
            return Err(WorkerServiceError::Internal(
                "tool allocation and ordinary admission decisions disagree".into(),
            ));
        }
        Ok((target, component, command_path, final_key))
    }

    pub(crate) async fn standalone_tool_owner(
        &self,
        component: &Component,
        tool_name: &str,
        command_path: &[String],
        request_key: &InvocationRequestKey,
    ) -> WorkerResult<(AgentId, Option<IdempotencyKey>)> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        let type_id = self
            .agent_types
            .tool_type_id(component.environment_id, &name)
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!("tool '{name}' is not registered"))
            })?;
        Ok(Self::standalone_tool_identity(
            component.environment_id,
            type_id,
            &name,
            command_path,
            request_key,
        ))
    }

    fn standalone_tool_identity(
        environment_id: EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
        name: &ToolName,
        command_path: &[String],
        request_key: &InvocationRequestKey,
    ) -> (AgentId, Option<IdempotencyKey>) {
        let unique =
            StandaloneToolInvocation::for_request(environment_id, name, command_path, request_key);
        (
            AgentId::standalone_tool_invocation(environment_id, type_id, unique),
            Some(IdempotencyKey::new(unique.to_string())),
        )
    }

    /// The canonical form of `command_path` in the tool named `tool_name` as `owner` of
    /// `component` sees it. Invocation IDs are derived from the canonical form, so an alias and
    /// the name of a command give the same ID.
    async fn canonical_tool_command_path(
        &self,
        component: &Component,
        owner: &ToolBindingOwner,
        tool_name: &str,
        command_path: &[String],
        auth: &AuthCtx,
    ) -> WorkerResult<Vec<String>> {
        let (definition, _) = self
            .effective_tool_definition(component, owner, tool_name, auth)
            .await?;
        definition
            .canonical_command_path(command_path)
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!(
                    "command path {command_path:?} does not name a command of tool '{tool_name}'"
                ))
            })
    }

    /// REST invoke: on the agent with `agentId`, which must have the type, or on the agent of
    /// `parameters`, which upserts a durable agent and reaches an instance of its own for an
    /// ephemeral type.
    pub async fn invoke_agent_rest(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
        request: AgentInvocationRequest,
        idempotency_key: Option<IdempotencyKey>,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentInvocationResult> {
        let method_name = request.method.clone();
        let proto_mode = match request.mode {
            AgentInvocationMode::Await => {
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32
            }
            AgentInvocationMode::Schedule => {
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32
            }
        };
        let request_key = InvocationRequestKey::external(
            self.rest_idempotency_scope(&auth),
            idempotency_key.as_ref(),
        );
        let access = AgentAccess::invoke(&method_name);
        let expected_fingerprint = request.expected_fingerprint;
        let (target, component, freshness_disposition) =
            match (request.agent_id, request.parameters) {
                (Some(agent_id), None) => {
                    let (retained, refused) = self
                        .split_retained_agent_types(environment_id, agent_type_name, &auth)
                        .await
                        .map_err(|error| match error {
                            WorkerServiceError::RegistryServiceError(
                                RegistryServiceError::NotFound(_),
                            ) => WorkerServiceError::AgentNotFound(agent_id),
                            other => other,
                        })?;
                    let of_the_agent = |(registered, _): &&(RegisteredAgentType, Component)| {
                        agent_id.type_id() == Some(registered.type_id)
                    };
                    if !retained.iter().any(|entry| of_the_agent(&entry)) {
                        // The refusal that answers the request gets its record: the refusal of the
                        // agent's own registration, else the first one when none is allowed. A
                        // refusal of another registration is not the answer, so it writes nothing.
                        let answer = refused
                            .iter()
                            .find(of_the_agent)
                            .or(if retained.is_empty() {
                                refused.first()
                            } else {
                                None
                            });
                        if let Some((_, component)) = answer {
                            self.record_type_refusal(&auth, component, agent_type_name, surface)
                                .await;
                        }
                        return Err(WorkerServiceError::AgentNotFound(agent_id));
                    }
                    let agent = self
                        .managed_agent(
                            &OwnedAgentId::new(environment_id, &agent_id),
                            expected_fingerprint,
                            &auth,
                            &access,
                            surface,
                        )
                        .await?;
                    if agent.metadata.agent_type_name.as_ref() != Some(agent_type_name) {
                        return Err(WorkerServiceError::AgentNotFound(agent_id));
                    }
                    (
                        agent.routed(),
                        agent.component,
                        InvocationFreshnessDisposition::MayExist,
                    )
                }
                (None, Some(parameters)) => {
                    let (registered, component) = self
                        .deployed_agent_type(environment_id, agent_type_name, &auth, surface)
                        .await?;
                    let constructor = Self::rest_constructor(&registered, parameters)?;
                    let (target, freshness_disposition) = Self::invocation_target(
                        environment_id,
                        &registered,
                        &component,
                        &constructor,
                        &request_key,
                        &method_name,
                    )?;
                    self.authorize_routed(&auth, &component, &target, &access, surface)
                        .await?;
                    let freshness_disposition = if expected_fingerprint.is_some() {
                        InvocationFreshnessDisposition::MayExist
                    } else {
                        freshness_disposition
                    };
                    (target, component, freshness_disposition)
                }
                _ => {
                    return Err(WorkerServiceError::TypeChecker(
                        "exactly one of agentId and parameters is required".to_string(),
                    ));
                }
            };
        let method_parameters = request.method_parameters.into_inner();

        let proto_method_parameters: golem_schema::proto::golem::schema::SchemaValue =
            method_parameters.try_into().map_err(|error| {
                WorkerServiceError::TypeChecker(format!(
                    "Agent method parameters cannot cross the worker boundary: {error}"
                ))
            })?;
        let (method_parameters, _) = golem_common::model::agent::NativeMethodInput::capture(
            proto_method_parameters,
            Vec::new(),
        )
        .map_err(WorkerServiceError::TypeChecker)?;

        let proto_schedule_at = request.schedule_at.map(|dt| ::prost_types::Timestamp {
            seconds: dt.0.as_nanosecond().div_euclid(1_000_000_000) as i64,
            nanos: dt.0.as_nanosecond().rem_euclid(1_000_000_000) as i32,
        });

        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();

        let mut output = self
            .worker_client
            .invoke_agent(
                &target,
                Some(method_name.clone()),
                Some(golem_common::model::agent::AgentMethodInput::Native(
                    method_parameters.for_external_rest(),
                )),
                proto_mode,
                proto_schedule_at,
                request_key,
                None,
                None,
                freshness_disposition,
                Vec::new(),
                environment_id,
                component.account_id,
                auth.clone(),
                caller,
                None,
                None,
                expected_fingerprint,
                false,
            )
            .await?;

        let response_agent_id = output.agent_id.take().unwrap_or(target.agent_id);
        let response_idempotency_key = output
            .idempotency_key
            .ok_or_else(|| WorkerServiceError::Internal("Missing idempotency key".to_string()))?;
        let background_failure = output
            .background_failure
            .take()
            .map(invocations::background_failure);

        match output.result {
            golem_common::model::AgentInvocationResult::AgentMethod {
                output: output_value,
            } => {
                let decode_revision = output.component_revision.ok_or_else(|| {
                    WorkerServiceError::Internal("method result has no execution revision".into())
                })?;
                let typed_output = self
                    .agent_method_output_to_external(
                        component.id,
                        decode_revision,
                        agent_type_name,
                        &method_name,
                        output_value,
                    )
                    .await?;
                Ok(AgentInvocationResult {
                    agent_id: response_agent_id,
                    idempotency_key: response_idempotency_key,
                    result: Some(typed_output),
                    component_revision: Some(decode_revision),
                    background_failure,
                })
            }
            _ => Ok(AgentInvocationResult {
                agent_id: response_agent_id,
                idempotency_key: response_idempotency_key,
                result: None,
                component_revision: output.component_revision,
                background_failure,
            }),
        }
    }

    /// Decodes an agent method's result with the method's output schema at the revision that
    /// produced it, so a method that a later revision removed still decodes.
    async fn agent_method_output_to_external(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        agent_type_name: &AgentTypeName,
        method_name: &str,
        output_value: golem_common::schema::SchemaValue,
    ) -> WorkerResult<golem_common::schema::ExternalTypedSchemaValue> {
        let component = self
            .component_service
            .get_revision(component_id, revision)
            .await?;
        let agent_type = component
            .metadata
            .find_agent_type_by_name_ref(agent_type_name)
            .ok_or_else(|| {
                WorkerServiceError::Internal(format!(
                    "Agent type {agent_type_name} not found in component metadata at revision {revision}",
                ))
            })?;
        let method = agent_type
            .methods
            .iter()
            .find(|m| m.name == method_name)
            .ok_or_else(|| {
                WorkerServiceError::Internal(format!(
                    "Agent method {method_name} not found in agent type {agent_type_name} at revision {revision}",
                ))
            })?;
        let mut output_graph = agent_type.schema.clone();
        output_graph.root = method
            .output_schema
            .schema()
            .cloned()
            .unwrap_or_else(|| SchemaType::tuple(Vec::new()));
        TypedSchemaValue::new(output_graph, output_value)
            .try_into()
            .map_err(|error| {
                WorkerServiceError::Internal(format!(
                    "Agent method result cannot cross the external JSON boundary: {error}"
                ))
            })
    }
}

/// Converts a tool invocation's result to its REST form.
fn native_tool_result(
    result: Result<
        golem_common::model::tool::SerializableToolInvocationResult,
        golem_common::model::tool::SerializableToolRpcError,
    >,
) -> WorkerResult<NativeToolResult> {
    Ok(match result {
        Ok(success) => NativeToolResult::Success(NativeToolSuccess {
            result: success
                .result
                .map(|value| (*value).try_into().map(Box::new))
                .transpose()
                .map_err(|error| {
                    WorkerServiceError::Internal(format!(
                        "external tool result cannot cross the external JSON boundary: {error}"
                    ))
                })?,
        }),
        Err(error) => {
            if let golem_common::model::tool::SerializableToolRpcError::RemoteToolError(tool_error) =
                &error
                && let golem_common::model::tool::SerializableToolError::CustomError(value) =
                    tool_error.as_ref()
            {
                golem_common::schema::ExternalTypedSchemaValue::try_from(value.payload.clone())
                    .map_err(|error| {
                        WorkerServiceError::Internal(format!(
                            "external tool error cannot cross the external JSON boundary: {error}"
                        ))
                    })?;
            }
            NativeToolResult::Failure(NativeToolFailure { error })
        }
    })
}

/// The window of an oplog page read that a grant must cover: `count` indexes from `start`, cut at
/// `to` for a range read. The window has no end when its end is after the last index that a
/// `u64` holds.
fn oplog_page_window(start: u64, count: u64, to: Option<u64>) -> OplogResourcePattern {
    OplogResourcePattern::range(
        Some(start),
        start
            .checked_add(count.saturating_sub(1))
            .map(|end| to.map_or(end, |to| end.min(to))),
    )
}

mod invocations;

pub use invocations::InvocationListQuery;
pub(crate) use invocations::recorded_failure;

#[cfg(test)]
mod tests;
