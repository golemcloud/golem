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
use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity, EnvironmentName};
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
use golem_common::model::oplog::{
    OplogIndex, OplogRevisionScan, OplogScanAllowance, PublicOplogEntryRead,
};
use golem_common::model::tool::{
    ToolActivationSnapshot, ToolBindingOwner, ToolDeploymentState, ToolName,
};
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
                    owner: owner.into(),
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
    pub component_id: Option<ComponentId>,
    pub application: ApplicationName,
    pub environment: EnvironmentName,
    pub target: SessionInvocationTarget,
    pub component_revision: Option<ComponentRevision>,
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

    /// Decides the exact consumer declaration, command and arguments of a standalone call.
    #[allow(clippy::too_many_arguments)]
    async fn authorize_fresh_tool_owner(
        &self,
        auth_ctx: &AuthCtx,
        identity: &EnvironmentIdentity,
        tool_name: &ToolName,
        definition: &golem_common::schema::tool::Tool,
        command_path: &[String],
        input: &TypedSchemaValue,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<()> {
        use golem_service_base::model::auth::tool_invocation::{
            tool_invocation, tool_invocation_authorization,
        };
        let invocation = tool_invocation(definition, command_path, input)
            .map_err(WorkerServiceError::TypeChecker)?;
        let (operation, checks) =
            tool_invocation_authorization(identity, tool_name.clone(), &invocation)
                .map_err(WorkerServiceError::TypeChecker)?;
        self.decide(auth_ctx, access, operation, checks, surface)
            .await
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
                    .get_revision(
                        existing.agent_component_id()?,
                        existing.metadata.component_revision,
                    )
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
                .get_revision(
                    agent.agent_component_id()?,
                    agent.metadata.component_revision,
                )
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
    /// for the omitted entry; without it, the executor scans the oplog for it from
    /// `revision_scan`, or else from the retained start, within `allowance`, and gives no entry
    /// when the scan spends the allowance. `claims` reaches the executor only after the oplog
    /// read check.
    pub async fn get_oplog_entry(
        &self,
        agent_id: &OwnedAgentId,
        oplog_index: OplogIndex,
        component_revision: Option<ComponentRevision>,
        revision_scan: Option<OplogRevisionScan>,
        allowance: Option<OplogScanAllowance>,
        expected_fingerprint: Option<AgentFingerprint>,
        claims: ClaimVisibility,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> Result<PublicOplogEntryRead, WorkerServiceError> {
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
                revision_scan,
                allowance,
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

    pub async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result>
    {
        self.worker_client.relay_awaited_rpc(request).await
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
        let agent_id = self
            .prepare_invocation_lookup(&mut start, &auth_ctx, surface)
            .await?;
        self.worker_client
            .invoke_agent_session_one_shot(&agent_id, start)
            .await
    }

    async fn prepare_invocation_lookup(
        &self,
        start: &mut InvocationStart,
        auth_ctx: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<AgentId> {
        let environment_id = start_environment_id(start)?;
        let AgentTarget::Id(agent_id) = start_target(start)? else {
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
            .agent_for_invocation_read(
                environment_id,
                &agent_id,
                auth_ctx,
                &AgentAccess::on_invocation(
                    CatalogOperation::ReadInvocation,
                    invocation_id,
                    AgentPermission::Agent(AgentVerb::View, AgentResourcePattern::Any),
                ),
                surface,
            )
            .await?;
        if start
            .expected_callee_fingerprint
            .is_some_and(|fingerprint| {
                AgentFingerprint(fingerprint.into()) != agent.metadata.fingerprint
            })
        {
            return Err(WorkerServiceError::AgentNotFound(agent_id));
        }
        RoutedTarget::existing(agent_id, agent.metadata.agent_type_name.clone()).apply(start);
        start.mode = golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32;
        if let Some(tool) = start.external_tool.as_mut() {
            tool.admitted_activation = None;
        }
        start.freshness_disposition =
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32;
        start
            .expected_callee_fingerprint
            .get_or_insert(agent.metadata.fingerprint.0.into());
        start.component_owner_account_id = Some(agent.account_id.into());
        start.caller = Some(self.rest_caller(auth_ctx).into());
        start.auth_ctx = Some(auth_ctx.clone().into());
        Ok(agent_id)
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
        if observation_only
            && start
                .external_tool
                .as_ref()
                .is_some_and(|tool| tool.fresh_owner)
        {
            let agent_id = self
                .prepare_invocation_lookup(&mut start, &auth_ctx, surface)
                .await?;
            let request = stream::once(async move {
                InvocationRequest {
                    request: Some(invocation_request::Request::Start(start)),
                }
            })
            .chain(tail);
            return self
                .worker_client
                .invoke_agent_session(&agent_id, Box::pin(request))
                .await;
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
        let (target, component, owner_account_id) = if fresh_tool_owner {
            if component_id.is_some() {
                return Err(WorkerServiceError::TypeChecker(
                    "standalone tools do not accept a component selector".into(),
                ));
            }
            let Some(tool) = start.external_tool.as_ref() else {
                unreachable!("a fresh owner is an external tool's");
            };
            let input: TypedSchemaValue = tool
                .input
                .clone()
                .ok_or_else(|| {
                    WorkerServiceError::TypeChecker("external tool input is required".into())
                })?
                .try_into()
                .map_err(WorkerServiceError::TypeChecker)?;
            let (target, identity, command_path, final_key, admitted_activation) = self
                .standalone_tool_target(
                    environment_id,
                    &tool.tool_name,
                    &tool.command_path,
                    &input,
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
                tool.admitted_activation = Some(admitted_activation);
            }
            (target, None, identity.account_id)
        } else {
            let constructor = start
                .constructor
                .clone()
                .map(ParsedAgentKey::try_from)
                .transpose()
                .map_err(WorkerServiceError::TypeChecker)?;
            let (target, component) = self
                .resolve_requested_target(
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
                .await?;
            let account_id = component.account_id;
            (target, Some(component), account_id)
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
                    component.as_ref().ok_or_else(|| {
                        WorkerServiceError::TypeChecker(
                            "standalone tools cannot invoke agent methods".into(),
                        )
                    })?,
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
        start.component_owner_account_id = Some(owner_account_id.into());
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
            awaited_rpc_proof: None,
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
            component_id: Some(invocation_component.id),
            application: app_name,
            environment: env_name,
            target: SessionInvocationTarget::Method {
                agent_type: agent_type_name.0,
                method: method_name,
            },
            component_revision: Some(component_revision),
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
            .get_revision(
                ComponentId(identity.component_id.ok_or_else(|| {
                    WorkerServiceError::Internal("method session has no component identity".into())
                })?),
                revision,
            )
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
        let component_id = ComponentId(resume.identity.component_id.ok_or_else(|| {
            WorkerServiceError::TypeChecker("method session has no component identity".into())
        })?);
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
            component_id: Some(component_id),
            application: app_name,
            environment: env_name,
            target: resume.identity.target,
            component_revision: Some(component_revision),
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
        let agent_id = match start.target {
            PublicNativeToolTarget::Agent { agent_id } => Some(agent_id),
            PublicNativeToolTarget::Standalone {} => None,
        };
        let input_schema = start.input.graph;
        let value = decode_public_json_schema_value(
            &input_schema,
            &input_schema.root,
            &start.input.value,
            PublicStreamReferencePolicy::None,
            |_, _| unreachable!("stream references are rejected by the public value codec"),
        )?;
        let typed_input = TypedSchemaValue::new(input_schema.clone(), value.clone());
        let (
            routed,
            consumer,
            expected_callee_fingerprint,
            fresh_owner,
            command_path,
            final_key,
            _,
            admitted_activation,
        ) = self
            .tool_target(
                start.environment_id,
                agent_id,
                &request_key,
                &start.tool_name,
                &start.command_path,
                &typed_input,
                AgentVerb::Invoke,
                &auth,
                surface,
            )
            .await?;
        if consumer.application_name != app_name || consumer.environment_name != env_name {
            return Err(WorkerServiceError::TypeChecker(
                "component is not deployed in the requested application and environment"
                    .to_string(),
            )
            .into());
        }
        let agent_id = routed.agent_id;
        let expected_callee_fingerprint =
            expected_callee_fingerprint.map(|fingerprint| fingerprint.0.into());
        let input = golem_schema::proto::golem::schema::TypedSchemaValue {
            graph: Some(input_schema.clone().into()),
            value: Some(value.try_into().map_err(WorkerServiceError::TypeChecker)?),
        };
        let target = SessionInvocationTarget::ExternalTool {
            tool_name: start.tool_name.clone(),
            command_path: command_path.clone(),
        };
        let identity = SessionAgentIdentity {
            component_id: None,
            component_revision: None,
            agent_id,
            target: target.clone(),
        };
        validate_identity(&identity)?;
        let caller: golem_api_grpc::proto::golem::component::Caller = caller.into();
        let mut trusted_start = InvocationStart {
            awaited_rpc_proof: None,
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
            environment_id: Some(consumer.environment_id.into()),
            config: Vec::new(),
            component_owner_account_id: Some(consumer.account_id.into()),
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
                admitted_activation,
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
            component_id: None,
            application: app_name,
            environment: env_name,
            target,
            component_revision: None,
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
        let agent_id = resume.identity.agent_id;
        let existing = self
            .worker_client
            .get_metadata(&agent_id, resume.environment_id, false, auth.clone())
            .await?;
        let (consumer, standalone_tool) = if let Some(pin) = &existing.standalone_tool {
            self.authorize_tool_resume(
                &existing,
                parse_final_invocation_id(&resume.session.idempotency_key)?,
                AgentFingerprint(resume.session.callee_incarnation),
                &auth,
                surface,
            )
            .await?;
            let SessionInvocationTarget::ExternalTool {
                tool_name,
                command_path,
            } = &resume.identity.target
            else {
                return Err(WorkerServiceError::TypeChecker("not a tool session".into()).into());
            };
            if pin.tool_name.as_str() != tool_name || pin.command_path != *command_path {
                return Err(WorkerServiceError::TypeChecker(
                    "session does not match the accepted tool invocation".into(),
                )
                .into());
            }
            (pin.consumer.clone(), true)
        } else {
            let agent = self
                .managed_agent(
                    &OwnedAgentId::new(resume.environment_id, &agent_id),
                    None,
                    &auth,
                    &AgentAccess::unclassified([AgentPermission::Agent(
                        AgentVerb::Invoke,
                        AgentResourcePattern::Any,
                    )]),
                    surface,
                )
                .await?;
            (EnvironmentIdentity::from(&agent.component), false)
        };
        if consumer.application_name != app_name || consumer.environment_name != env_name {
            return Err(WorkerServiceError::TypeChecker(
                "session token does not name its consumer environment".into(),
            )
            .into());
        }
        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();
        let trusted_resume = ResumeAttach {
            idempotency_key: Some(
                parse_final_invocation_id(&resume.session.idempotency_key)
                    .map_err(PublicAgentSessionStartError::Worker)?
                    .into(),
            ),
            agent_id: Some(agent_id.into()),
            environment_id: Some(consumer.environment_id.into()),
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
            standalone_tool,
            component_id: None,
            application: app_name,
            environment: env_name,
            target: resume.identity.target,
            component_revision: None,
        })
    }

    async fn authorize_tool_resume(
        &self,
        existing: &crate::service::worker::ExistingAgent,
        invocation_id: InvocationId,
        fingerprint: AgentFingerprint,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<()> {
        use golem_service_base::model::auth::tool_invocation::{
            tool_invocation, tool_invocation_authorization,
        };
        let pin = existing.standalone_tool.as_ref().ok_or_else(|| {
            WorkerServiceError::Internal("tool resume has no accepted pin".into())
        })?;
        pin.validate_owner(
            existing.metadata.agent_id,
            existing.metadata.environment_id,
            existing.component_id,
        )
        .map_err(WorkerServiceError::Internal)?;
        if invocation_id != pin.invocation_id || fingerprint != existing.metadata.fingerprint {
            return Err(WorkerServiceError::AgentNotFound(
                existing.metadata.agent_id,
            ));
        }
        if !auth.is_system() && !pin.caller.is_same_starter(&self.rest_caller(auth)) {
            return Err(AuthServiceError::Unauthorized(
                AuthorizationError::SystemOnlyActionNotAllowed(
                    "standalone tool reconnect requires the invocation starter".into(),
                ),
            )
            .into());
        }
        // Resume and Takeover both grant attachment control. Neither is a read-only mode.
        let accepted = self
            .worker_client
            .get_metadata_with_tool_input(
                &existing.metadata.agent_id,
                existing.metadata.environment_id,
                false,
                Some((fingerprint, invocation_id)),
                auth.clone(),
            )
            .await?;
        if accepted.metadata.fingerprint != fingerprint
            || accepted.standalone_tool.as_ref() != Some(pin)
        {
            return Err(WorkerServiceError::AgentNotFound(
                existing.metadata.agent_id,
            ));
        }
        let input = accepted.standalone_tool_input.as_ref().ok_or_else(|| {
            WorkerServiceError::Internal(
                "tool resume has no accepted invocation input evidence".into(),
            )
        })?;
        let actual = tool_invocation(
            Self::tool_definition(&pin.activation),
            &pin.command_path,
            &input.input,
        )
        .map_err(WorkerServiceError::TypeChecker)?;
        let (operation, checks) =
            tool_invocation_authorization(&pin.consumer, pin.tool_name.clone(), &actual)
                .map_err(WorkerServiceError::TypeChecker)?;
        self.decide_with(
            &self.audit,
            auth,
            self.entry_request(auth, operation),
            checks,
            surface,
        )
        .await
        .map_err(AuthServiceError::Unauthorized)?;
        Ok(())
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
        let existing = self
            .worker_client
            .get_metadata(&agent_id, environment_id, false, auth.clone())
            .await?;
        if existing.standalone_tool.is_some() {
            let invocation_id = InvocationId(
                resume
                    .idempotency_key
                    .ok_or_else(|| {
                        WorkerServiceError::TypeChecker("resume invocation id not found".into())
                    })?
                    .into(),
            );
            let fingerprint = AgentFingerprint(
                resume
                    .expected_callee_fingerprint
                    .ok_or_else(|| {
                        WorkerServiceError::TypeChecker("resume fingerprint not found".into())
                    })?
                    .into(),
            );
            self.authorize_tool_resume(&existing, invocation_id, fingerprint, &auth, surface)
                .await?;
        } else {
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
        }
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

    /// The target of a tool call: an existing host agent, or a standalone declaration owner.
    /// Returns the target, the consumer identity, the expected fingerprint of an
    /// existing agent, whether the owner is fresh, and the canonical form of the command path,
    /// from which the invocation ID and a fresh owner's agent ID are derived, the final key,
    /// and the validated tool name.
    #[allow(clippy::too_many_arguments)]
    async fn tool_target(
        &self,
        environment_id: EnvironmentId,
        agent_id: Option<AgentId>,
        request_key: &InvocationRequestKey,
        tool_name: &str,
        command_path: &[String],
        input: &TypedSchemaValue,
        verb: AgentVerb,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(
        RoutedTarget,
        EnvironmentIdentity,
        Option<AgentFingerprint>,
        bool,
        Vec<String>,
        Option<IdempotencyKey>,
        ToolName,
        Option<Vec<u8>>,
    )> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        match agent_id {
            Some(agent_id) => {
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
                    EnvironmentIdentity::from(&agent.component),
                    Some(fingerprint),
                    false,
                    command_path,
                    None,
                    name,
                    None,
                ))
            }
            None => {
                let (target, identity, command_path, final_key, admitted_activation) = self
                    .standalone_tool_target(
                        environment_id,
                        tool_name,
                        command_path,
                        input,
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
                Ok((
                    target,
                    identity,
                    None,
                    true,
                    command_path,
                    final_key,
                    name,
                    Some(admitted_activation),
                ))
            }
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
        let typed_input: TypedSchemaValue = request
            .input
            .as_ref()
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker("external tool input is required".into())
            })?
            .clone()
            .into_inner();
        let (
            target,
            identity,
            expected_callee_fingerprint,
            fresh_owner,
            command_path,
            final_key,
            name,
            admitted_activation,
        ) = self
            .tool_target(
                environment_id,
                request.agent_id,
                &request_key,
                &request.tool_name,
                &request.command_path,
                &typed_input,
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
            awaited_rpc_proof: None,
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
            component_owner_account_id: Some(identity.account_id.into()),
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
                admitted_activation,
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
        if let Some(agent_id) = request.agent_id {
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
                    (OwnerKind::ComponentAgent, Some(agent_type_name)) => agent_type_name.clone(),
                    _ => {
                        return Err(WorkerServiceError::TypeChecker(
                            "existing external-tool target is not a real component agent"
                                .to_string(),
                        ));
                    }
                };
            let (definition, deployment_revision) = self
                .effective_tool_definition(
                    &agent.component,
                    &ToolBindingOwner::AgentType { agent_type_name },
                    tool_name.as_str(),
                    &auth,
                )
                .await?;
            return Ok(NativeToolDefinition {
                definition,
                component_revision: Some(agent.component.revision),
                deployment_revision,
            });
        }
        let identity = self
            .agent_types
            .environment_identity(environment_id)
            .await?;
        self.authorize_declaration_view(&auth, &identity, &tool_name, surface)
            .await?;
        let state = self
            .agent_types
            .tool_deployment(environment_id)
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker("no tool deployment is active".into())
            })?;
        let activation = self
            .resolve_tool_activation(
                &state,
                &identity,
                &ToolBindingOwner::Declaration,
                &tool_name,
                &auth,
            )
            .await?;
        let component_revision = match activation.binding.source {
            golem_common::model::tool::ToolSource::Component {
                component_revision, ..
            } => Some(component_revision),
            golem_common::model::tool::ToolSource::Host { .. } => None,
        };
        Ok(NativeToolDefinition {
            definition: Self::tool_definition(&activation).clone(),
            component_revision,
            deployment_revision: state.deployment_revision,
        })
    }

    async fn authorize_declaration_view(
        &self,
        auth: &AuthCtx,
        identity: &EnvironmentIdentity,
        tool_name: &ToolName,
        surface: Surface,
    ) -> WorkerResult<()> {
        let (operation, checks) =
            golem_service_base::model::auth::tool_invocation::tool_view_authorization(
                identity,
                tool_name.clone(),
            )
            .map_err(WorkerServiceError::TypeChecker)?;
        self.decide_with(
            &self.audit,
            auth,
            self.entry_request(auth, operation),
            checks,
            surface,
        )
        .await
        .map_err(AuthServiceError::Unauthorized)?;
        Ok(())
    }

    /// The declaration's canonical definition, with the deployment revision that selected it.
    /// The owner attributes the activation; it does not select the declaration's configuration.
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
        let identity = EnvironmentIdentity::from(component);
        let activation = self
            .resolve_tool_activation(&state, &identity, owner, &tool_name, auth)
            .await?;
        Ok((
            Self::tool_definition(&activation).clone(),
            state.deployment_revision,
        ))
    }

    fn tool_definition(activation: &ToolActivationSnapshot) -> &golem_common::schema::tool::Tool {
        activation
            .middleware_chain
            .as_ref()
            .map(|chain| &chain.effective_definition)
            .unwrap_or(&activation.registered_tool.definition)
    }

    async fn resolve_tool_activation(
        &self,
        state: &ToolDeploymentState,
        identity: &EnvironmentIdentity,
        owner: &ToolBindingOwner,
        tool_name: &ToolName,
        auth: &AuthCtx,
    ) -> WorkerResult<ToolActivationSnapshot> {
        if let Some(activation) = state
            .declaration_activation(tool_name, &ToolBindingOwner::Declaration)
            .map_err(WorkerServiceError::TypeChecker)?
        {
            return Ok(activation);
        }
        {
            if !state.mcp_imports.is_empty() {
                self.agent_types
                    .authorize_environment(identity.environment_id, auth)
                    .await?;
            }
            for index in 0..state.mcp_imports.len() {
                let source = golem_common::model::mcp_import::McpImportSource {
                    environment_id: identity.environment_id,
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
                            state,
                            identity,
                            owner,
                        )
                        .map_err(WorkerServiceError::TypeChecker)?;
                    return Ok(activation);
                }
            }
            Err(WorkerServiceError::TypeChecker(format!(
                "tool '{tool_name}' is not registered"
            )))
        }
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
                    .get_revision(
                        existing.agent_component_id()?,
                        existing.metadata.component_revision,
                    )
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
        tool_name: &str,
        command_path: &[String],
        input: &TypedSchemaValue,
        request_key: &InvocationRequestKey,
        access: &AgentAccess,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(
        RoutedTarget,
        EnvironmentIdentity,
        Vec<String>,
        Option<IdempotencyKey>,
        Vec<u8>,
    )> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        let identity = self
            .agent_types
            .environment_identity(environment_id)
            .await?;
        if let Some((operation, checks)) =
            golem_service_base::model::auth::tool_invocation::tool_invocation_denial_preflight(
                auth,
                &identity,
                &name,
                command_path,
            )
            .map_err(WorkerServiceError::TypeChecker)?
        {
            self.decide_with(
                &self.audit.denials_only(),
                auth,
                self.access_request(auth, access, operation),
                checks,
                surface,
            )
            .await
            .map_err(AuthServiceError::Unauthorized)?;
            return Err(WorkerServiceError::Internal(
                "tool denial preflight and ordinary admission decisions disagree".into(),
            ));
        }
        let state = self.agent_types.tool_deployment(environment_id).await?;
        let activation = state
            .as_ref()
            .map(|state| state.declaration_activation(&name, &ToolBindingOwner::Declaration))
            .transpose()
            .map_err(WorkerServiceError::TypeChecker)?
            .flatten();
        // The root has no aliases. Named retries use the current presentation, not the
        // retained activation: an old canonical spelling may now name another command.
        let retained_path = if command_path.is_empty() {
            Some(Vec::new())
        } else if let Some(activation) = &activation {
            Self::tool_definition(activation).canonical_command_path(command_path)
        } else if let Some(state) = &state {
            let registrations = state
                .registered_tool_middlewares
                .values()
                .cloned()
                .collect::<Vec<_>>();
            let configuration = &state.tool_middleware_configuration;
            golem_common::model::tool_middleware::compile::tool_middleware_command_presentation(
                &registrations,
                &configuration.universal,
                configuration.environment_bindings.get(&name),
                None,
            )
            .map_err(WorkerServiceError::TypeChecker)?
            .map_or_else(
                || Some(command_path.to_vec()),
                |definition| definition.canonical_command_path(command_path),
            )
        } else {
            Some(command_path.to_vec())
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
            match self
                .worker_client
                .get_metadata(&owner, environment_id, false, auth.clone())
                .await
            {
                Ok(existing) => {
                    if existing.metadata.owner_kind != OwnerKind::StandaloneTool {
                        return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                            agent_id: owner,
                        }
                        .into());
                    }
                    let pin = existing.standalone_tool.ok_or_else(|| {
                        WorkerServiceError::Internal(
                            "Standalone tool metadata has no accepted activation".into(),
                        )
                    })?;
                    pin.validate_owner(owner, environment_id, existing.component_id)
                        .map_err(WorkerServiceError::TypeChecker)?;
                    if pin.tool_name != name || pin.command_path != command_path {
                        return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                            agent_id: owner,
                        }
                        .into());
                    }
                    self.authorize_fresh_tool_owner(
                        auth,
                        &pin.consumer,
                        &name,
                        Self::tool_definition(&pin.activation),
                        &command_path,
                        input,
                        access,
                        surface,
                    )
                    .await?;
                    let admitted_activation =
                        golem_common::serialization::serialize(&(&pin.consumer, &pin.activation))
                            .map_err(WorkerServiceError::Internal)?;
                    return Ok((
                        RoutedTarget::fresh_tool_owner(owner),
                        pin.consumer,
                        command_path,
                        final_key,
                        admitted_activation,
                    ));
                }
                Err(error) if is_agent_not_found(&error) => {
                    if access.is_lookup() {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if access.is_lookup() {
            return Err(WorkerServiceError::TypeChecker(
                "tool lookup has no retained owner".into(),
            ));
        }
        let state = state.ok_or_else(|| {
            WorkerServiceError::TypeChecker("no tool deployment is active".into())
        })?;
        let activation = match activation {
            Some(activation) => activation,
            None => {
                self.resolve_tool_activation(
                    &state,
                    &identity,
                    &ToolBindingOwner::Declaration,
                    &name,
                    auth,
                )
                .await?
            }
        };
        let definition = Self::tool_definition(&activation);
        let command_path = definition
            .canonical_command_path(command_path)
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!(
                    "command path {command_path:?} does not name a command of tool '{name}'"
                ))
            })?;
        let actual = golem_service_base::model::auth::tool_invocation::tool_invocation(
            definition,
            &command_path,
            input,
        )
        .map_err(WorkerServiceError::TypeChecker)?;
        let retained = self.agent_types.tool_type_id(environment_id, &name).await?;
        let allocation = match retained {
            Some(type_id) => {
                golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation::Allowed(
                    type_id,
                )
            }
            None => {
                self.agent_types
                    .allocate_imported_tool_type_id(
                        &golem_service_base::model::auth::tool_invocation::ImportedToolInvocation {
                            environment_id,
                            tool_name: name.clone(),
                            command_path: command_path.clone(),
                            unique: StandaloneToolInvocation::for_request(
                                environment_id,
                                &name,
                                &command_path,
                                request_key,
                            ),
                            input: input.clone(),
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
        let target = RoutedTarget::fresh_tool_owner(owner);
        if matches!(allocation, ToolTypeIdAllocation::Denied(_)) {
            let (operation, checks) =
                golem_service_base::model::auth::tool_invocation::tool_invocation_authorization(
                    &identity,
                    name.clone(),
                    &actual,
                )
                .map_err(WorkerServiceError::TypeChecker)?;
            self.decide_with(
                &self.audit.denials_only(),
                auth,
                self.access_request(auth, access, operation),
                checks,
                surface,
            )
            .await
            .map_err(AuthServiceError::Unauthorized)?;
            return Err(WorkerServiceError::Internal(
                "tool allocation and ordinary admission decisions disagree".into(),
            ));
        }
        self.authorize_fresh_tool_owner(
            auth,
            &identity,
            &name,
            definition,
            &command_path,
            input,
            access,
            surface,
        )
        .await?;
        let admitted_activation = golem_common::serialization::serialize(&(&identity, &activation))
            .map_err(WorkerServiceError::Internal)?;
        Ok((
            target,
            identity,
            command_path,
            final_key,
            admitted_activation,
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
mod tests {
    use golem_common::model::caller::ClaimVisibility;
    use golem_service_base::model::auth::surface::Surface;

    fn test_golem_issuer() -> GolemIssuer {
        "https://golem.test".parse().unwrap()
    }

    use super::{
        AgentBinding, PublicAgentSessionStart, PublicAgentSessionStartError, RequestOrigin,
        WorkerService, agent_verb_for_invocation_mode, decode_public_agent_config,
        decode_public_schema_value,
    };
    use crate::api::agents::{
        AgentInvocationMode, AgentInvocationRequest, AgentKeyRequest, CreateAgentRequest,
        NativeToolDefinition, NativeToolDescribeRequest, NativeToolInvocationMode,
        NativeToolInvocationRequest, NativeToolResult,
    };
    use crate::service::agent_resolution_cache::AgentResolutionCache;
    use crate::service::agent_types::AgentTypeResolver;
    use crate::service::auth::{AuthService, AuthServiceError};
    use crate::service::component::{ComponentService, ComponentServiceError};
    use crate::service::limit::{LimitService, LimitServiceError};
    use crate::service::worker::FoundAgents;
    use crate::service::worker::{
        ExistingAgent, InvocationCallerRead, RoutedTarget, WorkerClient, WorkerResult,
        WorkerServiceError, WorkerStream,
    };
    use async_trait::async_trait;
    use futures::{StreamExt, stream};
    use golem_api_grpc::proto::golem::worker::{
        InvocationContext, InvocationStart, LogEvent, ResumeAttach, ResumeOperation,
        invocation_request,
    };
    use golem_common::base_model::component_metadata::KnownExports;
    use golem_common::base_model::environment_plugin_grant::EnvironmentPluginGrantId;
    use golem_common::base_model::plugin_registration::PluginRegistrationId;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::agent::{
        AgentConfigEntryDto, AgentMetadataDto, AgentTarget, AgentUpdateMode, ResolvedRevert,
        RevertLastInvocations, RevertToOplogIndex, RevertWorkerTarget,
    };
    use golem_common::model::agent::{
        AgentConfigSource, AgentKey, AgentMode, AgentTypeName, HttpEndpointDetails,
        InvocationFreshnessDisposition, OwnerKind, ParsedAgentKey, RegisteredAgentType,
        RegisteredAgentTypeImplementer, ResolvedAgentType, Snapshotting,
    };
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::caller::{Caller, Principal};
    use golem_common::model::card::owner::{AgentOwnerLeafPattern, AgentOwnerPattern};
    use golem_common::model::card::{
        AgentInvocationIdPattern, AgentMethodName, AgentPluginName, AgentResourcePattern,
        AgentVerb, Card, CardId, ClassPermissionTarget, EffectiveSurface, FilesystemPathPattern,
        FilesystemResourcePattern, FilesystemVerb, GrantSurface, OplogResourcePattern, OplogVerb,
        PartChecks, PermissionPattern, PermissionTarget, PolymorphicCard, StoredCard,
    };
    use golem_common::model::component::{
        CanonicalFilePath, ComponentId, ComponentName, ComponentRevision, InstalledPlugin,
        PluginPriority,
    };
    use golem_common::model::component_metadata::{AgentTypeProvisionConfig, ComponentMetadata};
    use golem_common::model::deployment::{CurrentDeploymentRevision, DeploymentRevision};
    use golem_common::model::diff::Hash;
    use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity, EnvironmentName};
    use golem_common::model::filesystem::{
        FileByteSelection, FileReadHead, FileReadMode, FileReadSource,
    };
    use golem_common::model::golem_issuer::GolemIssuer;
    use golem_common::model::invocation_session_public::{
        InvocationSelector, PublicAgentTarget, PublicConfigEntry,
    };
    use golem_common::model::json::NormalizedJsonValue;
    use golem_common::model::oplog::{OplogCursor, OplogIndex};
    use golem_common::model::tool::{ToolBindingOwner, ToolDeploymentState, ToolName};
    use golem_common::model::type_id::{TypeId, TypeIdKind};
    use golem_common::model::{
        AgentFilter, AgentFingerprint, AgentId, AgentStatus, IdempotencyKey, InvocationRequestKey,
        OwnedAgentId, PageScanGrant, PageScanRequest, ScanCursor, Timestamp,
    };
    use golem_common::model::{AgentInvocationOutput, IdempotencyScope};
    use golem_common::schema::agent::AgentConfigDeclarationSchema;
    use golem_common::schema::{
        AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, ExternalSchemaValue,
        InputSchema, NamedField, OutputSchema, SchemaGraph, SchemaType, SchemaValue,
        TypedSchemaValue,
    };
    use golem_schema::Empty;
    use golem_service_base::clients::registry::{
        RegistryService, RegistryServiceError, ResolvedTypeId,
    };
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_service_base::model::auth::AuthCtx;
    use golem_service_base::model::component::Component;
    use golem_service_base::model::{ComponentFileSystemNode, GetOplogResponse};
    use jiff::Timestamp as JiffTimestamp;
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use test_r::test;
    use uuid::Uuid;

    fn empty_constructor_parameters() -> golem_common::schema::TypedSchemaValue {
        golem_common::schema::TypedSchemaValue::new(
            SchemaGraph::anonymous(golem_common::schema::SchemaType::record(vec![])),
            golem_common::schema::SchemaValue::Record { fields: vec![] },
        )
    }

    #[test]
    fn public_agent_config_is_transcoded_to_canonical_json() {
        let graph = SchemaGraph::anonymous(SchemaType::string());
        let declarations = vec![
            AgentConfigDeclarationSchema {
                source: AgentConfigSource::Local,
                default_value: None,
                path: vec!["optional".to_string()],
                value_type: SchemaType::option(SchemaType::string()),
            },
            AgentConfigDeclarationSchema {
                source: AgentConfigSource::Local,
                default_value: None,
                path: vec!["result".to_string()],
                value_type: SchemaType::result(golem_common::schema::ResultSpec {
                    ok: Some(Box::new(SchemaType::string())),
                    err: None,
                }),
            },
            AgentConfigDeclarationSchema {
                source: AgentConfigSource::Local,
                default_value: None,
                path: vec!["variant".to_string()],
                value_type: SchemaType::variant(vec![golem_common::schema::VariantCaseType {
                    name: "payload".to_string(),
                    payload: Some(SchemaType::string()),
                    metadata: Default::default(),
                }]),
            },
            AgentConfigDeclarationSchema {
                source: AgentConfigSource::Local,
                default_value: None,
                path: vec!["union".to_string()],
                value_type: SchemaType::union(golem_common::schema::UnionSpec {
                    branches: vec![golem_common::schema::UnionBranch {
                        tag: "command".to_string(),
                        body: SchemaType::string(),
                        discriminator: golem_common::schema::DiscriminatorRule::Prefix {
                            prefix: "cmd:".to_string(),
                        },
                        metadata: Default::default(),
                    }],
                }),
            },
        ];
        let config = decode_public_agent_config(
            &graph,
            &declarations,
            vec![
                PublicConfigEntry {
                    path: vec!["optional".to_string()],
                    value: serde_json::json!("west"),
                },
                PublicConfigEntry {
                    path: vec!["result".to_string()],
                    value: serde_json::json!({"ok": "ready"}),
                },
                PublicConfigEntry {
                    path: vec!["variant".to_string()],
                    value: serde_json::json!({"payload": "value"}),
                },
                PublicConfigEntry {
                    path: vec!["union".to_string()],
                    value: serde_json::json!("cmd:run"),
                },
            ],
        )
        .unwrap();

        assert_eq!(config[0].value.0, serde_json::json!("west"));
        assert_eq!(config[1].value.0, serde_json::json!({"ok": "ready"}));
        assert_eq!(config[2].value.0, serde_json::json!({"payload": "value"}));
        assert_eq!(config[3].value.0, serde_json::json!("cmd:run"));
    }

    #[derive(Clone)]
    struct TestRegistryService {
        resolved: ResolvedAgentType,
        removed: bool,
        /// More retained registrations of the type, after the resolved one.
        older: Vec<RegisteredAgentType>,
        provisional_tool_state: Option<golem_common::model::tool::ToolDeploymentState>,
    }

    #[async_trait]
    impl RegistryService for TestRegistryService {
        async fn get_environment_owner(
            &self,
            environment_id: EnvironmentId,
        ) -> Result<EnvironmentIdentity, RegistryServiceError> {
            let registered = &self.resolved.registered_agent_type;
            let implementer = &registered.implemented_by;
            Ok(EnvironmentIdentity::from(&test_component(
                implementer.component_id,
                environment_id,
                implementer.account_id,
                implementer.component_revision,
                registered.agent_type.clone(),
            )))
        }

        async fn resolve_tool_type_id(
            &self,
            environment_id: EnvironmentId,
            name: &ToolName,
        ) -> Result<Option<golem_common::model::type_id::TypeId>, RegistryServiceError> {
            if environment_id != self.resolved.environment_id {
                return Ok(None);
            }
            Ok(match name.as_str() {
                "weather" => Some(1u32.try_into().unwrap()),
                "renamed-weather" => Some(44u32.try_into().unwrap()),
                _ => None,
            })
        }

        async fn resolve_mcp_import(
            &self,
            _: &golem_common::model::mcp_import::McpImportSource,
            _: &AuthCtx,
            _: bool,
        ) -> Result<golem_service_base::model::mcp_import::McpImportObservation, RegistryServiceError>
        {
            panic!("unexpected MCP discovery")
        }
        async fn get_mcp_runtime_credential(
            &self,
            _: &golem_common::model::mcp_import::McpImportSource,
            _: &AuthCtx,
        ) -> Result<golem_service_base::clients::registry::McpRuntimeCredential, RegistryServiceError>
        {
            panic!("unexpected MCP credential request")
        }
        async fn report_mcp_resource_unauthorized(
            &self,
            _: &golem_common::model::mcp_import::McpImportSource,
            _: &AuthCtx,
            _: Option<uuid::Uuid>,
        ) -> Result<(), RegistryServiceError> {
            panic!("unexpected MCP feedback")
        }
        async fn authenticate_token(
            &self,
            _: &golem_common::model::auth::TokenSecret,
        ) -> Result<AuthCtx, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_resource_limits(
            &self,
            _: AccountId,
            _metering: golem_service_base::clients::registry::ResourceUsageMetering,
        ) -> Result<golem_service_base::model::ResourceLimits, RegistryServiceError> {
            unimplemented!()
        }

        async fn update_worker_connection_limit(
            &self,
            _: AccountId,
            _: &golem_common::base_model::AgentId,
            _: bool,
        ) -> Result<(), RegistryServiceError> {
            unimplemented!()
        }

        async fn batch_update_resource_usage(
            &self,
            _: HashMap<AccountId, golem_service_base::clients::registry::ResourceUsageUpdate>,
        ) -> Result<golem_service_base::model::AccountResourceLimits, RegistryServiceError>
        {
            unimplemented!()
        }

        async fn download_component(
            &self,
            _: ComponentId,
            _: ComponentRevision,
        ) -> Result<Vec<u8>, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_component_metadata(
            &self,
            _: ComponentId,
            _: ComponentRevision,
        ) -> Result<Component, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_deployed_component_metadata(
            &self,
            _: ComponentId,
        ) -> Result<Component, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_all_deployed_component_revisions(
            &self,
            _: ComponentId,
        ) -> Result<Vec<Component>, RegistryServiceError> {
            unimplemented!()
        }

        async fn resolve_component(
            &self,
            _: AccountId,
            _: ApplicationId,
            _: EnvironmentId,
            _: &str,
        ) -> Result<Component, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_all_agent_types(
            &self,
            _: EnvironmentId,
            _: ComponentId,
            _: ComponentRevision,
        ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_agent_type(
            &self,
            _: EnvironmentId,
            _: ComponentId,
            _: ComponentRevision,
            _: &AgentTypeName,
        ) -> Result<RegisteredAgentType, RegistryServiceError> {
            unimplemented!()
        }

        async fn resolve_agent_type_by_names(
            &self,
            _: &ApplicationName,
            _: &EnvironmentName,
            _: &AgentTypeName,
            _: Option<DeploymentRevision>,
            _: Option<&str>,
            _: &AuthCtx,
        ) -> Result<ResolvedAgentType, RegistryServiceError> {
            Ok(self.resolved.clone())
        }

        async fn authorize_environment(
            &self,
            environment_id: EnvironmentId,
            auth_ctx: &AuthCtx,
        ) -> Result<(), RegistryServiceError> {
            use golem_common::model::card::owner::EnvironmentOwnerPattern;
            use golem_common::model::card::{EnvironmentResourcePattern, EnvironmentVerb};
            if environment_id != self.resolved.environment_id {
                return Err(RegistryServiceError::NotFound("environment".into()));
            }
            auth_ctx
                .authorize_permission(&PermissionTarget::Environment(ClassPermissionTarget {
                    owner: EnvironmentOwnerPattern::Environment {
                        account: AccountEmail::new("weather@golem"),
                        application: ApplicationName::try_from("weather-app").unwrap(),
                        environment: EnvironmentName::try_from("prod").unwrap(),
                    },
                    verb: Some(EnvironmentVerb::View),
                    resource: EnvironmentResourcePattern::Any,
                }))
                .map_err(|error| RegistryServiceError::Unauthorized(error.to_string()))
        }

        async fn resolve_type_id(
            &self,
            environment_id: EnvironmentId,
            type_id: TypeId,
        ) -> Result<Option<ResolvedTypeId>, RegistryServiceError> {
            if environment_id == self.resolved.environment_id && matches!(type_id.get(), 1 | 44) {
                return Ok(Some(ResolvedTypeId {
                    kind: TypeIdKind::Tool,
                    name: if type_id.get() == 1 {
                        "weather"
                    } else {
                        "renamed-weather"
                    }
                    .into(),
                    implemented_by: None,
                }));
            }
            if environment_id == self.resolved.environment_id && type_id.get() == 43 {
                return Ok(Some(ResolvedTypeId {
                    kind: TypeIdKind::Tool,
                    name: "test-tool".into(),
                    implemented_by: None,
                }));
            }
            let registered = &self.resolved.registered_agent_type;
            Ok(
                (environment_id == self.resolved.environment_id && type_id == registered.type_id)
                    .then(|| ResolvedTypeId {
                        kind: TypeIdKind::AgentType,
                        name: registered.agent_type.type_name.0.clone(),
                        implemented_by: Some(registered.implemented_by.clone()),
                    }),
            )
        }

        async fn resolve_agent_type_name(
            &self,
            environment_id: EnvironmentId,
            name: &AgentTypeName,
        ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
            let registered = &self.resolved.registered_agent_type;
            Ok((environment_id == self.resolved.environment_id
                && *name == registered.agent_type.type_name)
                .then(|| std::iter::once(registered.clone()).chain(self.older.iter().cloned()))
                .into_iter()
                .flatten()
                .collect())
        }

        async fn get_deployed_agent_type(
            &self,
            environment_id: EnvironmentId,
            agent_type_name: &AgentTypeName,
        ) -> Result<Option<RegisteredAgentType>, RegistryServiceError> {
            let registered = &self.resolved.registered_agent_type;
            Ok((!self.removed
                && environment_id == self.resolved.environment_id
                && *agent_type_name == registered.agent_type.type_name)
                .then(|| registered.clone()))
        }

        async fn get_active_routes_for_domain(
            &self,
            _: &golem_common::model::domain_registration::Domain,
        ) -> Result<golem_service_base::custom_api::CompiledRoutes, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_active_compiled_mcps_for_domain(
            &self,
            _: &golem_common::model::domain_registration::Domain,
        ) -> Result<golem_service_base::mcp::CompiledMcp, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_current_environment_state(
            &self,
            environment_id: EnvironmentId,
        ) -> Result<golem_service_base::model::environment::EnvironmentState, RegistryServiceError>
        {
            if self.removed {
                return Ok(golem_service_base::model::environment::EnvironmentState {
                    agent_deployment_details: HashMap::new(),
                    agent_secrets: HashMap::new(),
                    retry_policies: vec![],
                    tool_deployment: None,
                });
            }
            if let Some(state) = &self.provisional_tool_state {
                return Ok(golem_service_base::model::environment::EnvironmentState {
                    agent_deployment_details: HashMap::new(),
                    agent_secrets: HashMap::new(),
                    retry_policies: vec![],
                    tool_deployment: Some(state.clone()),
                });
            }
            let registered = &self.resolved.registered_agent_type;
            let implementer = &registered.implemented_by;
            let component = test_component(
                implementer.component_id,
                environment_id,
                implementer.account_id,
                implementer.component_revision,
                registered.agent_type.clone(),
            );
            Ok(golem_service_base::model::environment::EnvironmentState {
                agent_deployment_details: HashMap::new(),
                agent_secrets: HashMap::new(),
                retry_policies: vec![],
                tool_deployment: Some(crate::service::component::tests::tool_deployment_state(
                    &component,
                    "weather",
                    weather_tool_definition(),
                    [],
                )),
            })
        }

        async fn get_resource_definition_by_id(
            &self,
            _: golem_common::model::quota::ResourceDefinitionId,
        ) -> Result<golem_common::model::quota::ResourceDefinition, RegistryServiceError> {
            unimplemented!()
        }

        async fn get_resource_definition_by_name(
            &self,
            _: EnvironmentId,
            _: golem_common::model::quota::ResourceName,
        ) -> Result<golem_common::model::quota::ResourceDefinition, RegistryServiceError> {
            unimplemented!()
        }

        async fn subscribe_registry_invalidations(
            &self,
            _: Option<u64>,
        ) -> Result<
            Pin<
                Box<
                    dyn futures::Stream<
                            Item = Result<
                                golem_common::model::agent::RegistryInvalidationEvent,
                                RegistryServiceError,
                            >,
                        > + Send,
                >,
            >,
            RegistryServiceError,
        > {
            unimplemented!()
        }

        async fn run_registry_invalidation_event_subscriber(
            &self,
            _: &'static str,
            _: Option<tokio_util::sync::CancellationToken>,
            _: Arc<dyn golem_service_base::clients::registry::RegistryInvalidationHandler>,
        ) {
            unimplemented!()
        }
    }

    struct StaticComponentService {
        components: Vec<Component>,
        tool_state: Option<golem_common::model::tool::ToolDeploymentState>,
        tool_queries: Mutex<Vec<(EnvironmentId, ComponentId, ComponentRevision)>>,
        revision_gate: Mutex<Option<Arc<crate::service::component::tests::LookupGate>>>,
    }

    #[async_trait]
    #[golem_async_trait::region_simple]
    impl ComponentService for StaticComponentService {
        async fn invalidate_current(&self) {}

        async fn get_tool_deployment_state(
            &self,
            environment_id: EnvironmentId,
            component_id: ComponentId,
            revision: ComponentRevision,
        ) -> Result<
            Option<Arc<golem_common::model::tool::ToolDeploymentState>>,
            ComponentServiceError,
        > {
            self.tool_queries
                .lock()
                .unwrap()
                .push((environment_id, component_id, revision));
            Ok(self.tool_state.clone().map(Arc::new))
        }

        async fn get_current_by_id_in_cache(&self, component_id: ComponentId) -> Option<Component> {
            self.components
                .iter()
                .filter(|component| component.id == component_id)
                .max_by_key(|component| component.revision)
                .cloned()
        }

        async fn get_current_by_id_uncached(
            &self,
            component_id: ComponentId,
        ) -> Result<Component, ComponentServiceError> {
            self.get_current_by_id_in_cache(component_id)
                .await
                .ok_or(ComponentServiceError::ComponentNotFound)
        }

        async fn get_revision(
            &self,
            component_id: ComponentId,
            component_revision: ComponentRevision,
        ) -> Result<Component, ComponentServiceError> {
            let gate = self.revision_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.started.add_permits(1);
                gate.release.acquire().await.unwrap().forget();
            }
            self.components
                .iter()
                .find(|component| {
                    component.id == component_id && component.revision == component_revision
                })
                .cloned()
                .ok_or(ComponentServiceError::ComponentNotFound)
        }

        async fn get_all_revisions(
            &self,
            component_id: ComponentId,
        ) -> Result<Vec<Component>, ComponentServiceError> {
            let components = self
                .components
                .iter()
                .filter(|component| component.id == component_id)
                .cloned()
                .collect::<Vec<_>>();
            if components.is_empty() {
                Err(ComponentServiceError::ComponentNotFound)
            } else {
                Ok(components)
            }
        }
    }

    struct AllowAllAuthService;

    #[async_trait]
    impl AuthService for AllowAllAuthService {
        async fn authenticate_token(
            &self,
            _: golem_common::model::auth::TokenSecret,
        ) -> Result<AuthCtx, AuthServiceError> {
            unimplemented!()
        }
    }

    struct NoopLimitService;

    #[async_trait]
    impl LimitService for NoopLimitService {
        async fn update_worker_connection_limit(
            &self,
            _: AccountId,
            _: &AgentId,
            _: bool,
        ) -> Result<(), LimitServiceError> {
            Ok(())
        }
    }

    type RecordedCardTransfer = (AgentId, EnvironmentId, Uuid, CardId, StoredCard, AuthCtx);

    /// The type IDs that `TestRegistryService` assigns to the tools `weather` and
    /// `renamed-weather`; the executor addresses of their standalone owners carry these tags.
    const STANDALONE_TOOL_TYPE_IDS: [u32; 2] = [1, 44];

    /// The attribution of the output of the tool `secret-tool`, run as `bin/secret-tool`.
    fn secret_tool_attribution() -> golem_common::model::oplog::PublicOplogEntryAttribution {
        use golem_common::model::oplog::{
            PublicAgentEntity, PublicAgentEntityKind, PublicEntityCallMode, PublicEntityInvocation,
            PublicEntityInvocationContext, PublicEntityInvocationOperation,
            PublicOplogEntryAttribution, PublicToolInvocationOperation,
        };
        PublicOplogEntryAttribution::entity(PublicEntityInvocationContext {
            invocation: PublicEntityInvocation {
                entity: PublicAgentEntity {
                    kind: PublicAgentEntityKind::Tool,
                    name: "secret-tool".to_string(),
                },
                start_index: OplogIndex::from_u64(3),
                call_mode: PublicEntityCallMode::Synchronous,
                operation: Some(PublicEntityInvocationOperation::Tool(
                    PublicToolInvocationOperation {
                        command_path: vec!["bin".to_string(), "secret-tool".to_string()],
                        has_stdin: false,
                        has_stdout: true,
                        declares_stdout: true,
                        has_stderr: false,
                        declares_stderr: false,
                    },
                )),
                env_overlay: Some(
                    [("SECRET_TOOL_TOKEN".to_string(), "secret-value".to_string())].into(),
                ),
            },
            ancestors: Vec::new(),
        })
    }

    /// The time of each entry of [`entity_log_page_entries`].
    const ENTITY_LOG_TIME: &str = "2026-01-02T03:04:05Z";
    /// The invocation that wrote the line of [`entity_log_page_entries`].
    const ENTITY_LOG_INVOCATION: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";

    /// A page of the recorded output of a tool: a line with a trace context, an entry that is not
    /// a `Log` entry, and a line that the page leaves out because it is too large.
    fn entity_log_page_entries() -> Vec<golem_common::model::oplog::PublicOplogPageEntry> {
        use golem_common::model::invocation_context::{SpanId, TraceId};
        use golem_common::model::oplog::public_oplog_entry::{LogParams, SuspendParams};
        use golem_common::model::oplog::{
            LogLevel, LogTraceContext, OmittedOplogEntry, PublicOplogEntry,
            PublicOplogEntryWithIndex, PublicOplogPageEntry,
        };
        use std::str::FromStr;
        let timestamp = golem_common::model::Timestamp::from_str(ENTITY_LOG_TIME).unwrap();
        vec![
            PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
                oplog_index: OplogIndex::from_u64(4),
                attribution: secret_tool_attribution(),
                entry: PublicOplogEntry::Log(LogParams {
                    timestamp,
                    invocation_id: Some(
                        uuid::Uuid::from_str(ENTITY_LOG_INVOCATION).unwrap().into(),
                    ),
                    level: LogLevel::Warn,
                    context: "tool-context".to_string(),
                    message: "hello\n".to_string(),
                    trace_context: Some(LogTraceContext {
                        trace_id: TraceId::generate(),
                        span_id: SpanId::generate(),
                    }),
                }),
            }),
            PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
                oplog_index: OplogIndex::from_u64(5),
                attribution: secret_tool_attribution(),
                entry: PublicOplogEntry::Suspend(SuspendParams { timestamp }),
            }),
            PublicOplogPageEntry::Omitted(OmittedOplogEntry {
                oplog_index: OplogIndex::from_u64(6),
                attribution: secret_tool_attribution(),
                timestamp,
                entry_type: "Log".to_string(),
                size: 1 << 20,
                component_revision: ComponentRevision::INITIAL,
            }),
        ]
    }

    struct RecordingWorkerClient {
        component_id: ComponentId,
        metadata_agent_type_name: Mutex<Option<AgentTypeName>>,
        metadata_canonical_key: Mutex<Option<String>>,
        created_targets: Mutex<Vec<RoutedTarget>>,
        invoked_targets: Mutex<Vec<RoutedTarget>>,
        created_agent_ids: Mutex<Vec<AgentId>>,
        created_callers: Mutex<Vec<Caller>>,
        forked_callers: Mutex<Vec<Caller>>,
        updated_callers: Mutex<Vec<Caller>>,
        /// Each control that reached the executor, with the requester that it carried.
        control_requesters: Mutex<Vec<(&'static str, Caller)>>,
        creating_idempotency_keys: Mutex<Vec<Option<IdempotencyKey>>>,
        creating_ignore_already_existing: Mutex<Vec<bool>>,
        metadata_environment_id: Mutex<Option<EnvironmentId>>,
        prepared_agent_ids: Mutex<Vec<AgentId>>,
        delivered_card_transfers: Mutex<Vec<RecordedCardTransfer>>,
        invocations: Mutex<Vec<(AgentId, IdempotencyKey, InvocationFreshnessDisposition)>>,
        invocation_inputs: Mutex<Vec<Option<golem_common::model::agent::AgentMethodInput>>>,
        invocation_modes_and_schedules: Mutex<Vec<(i32, Option<::prost_types::Timestamp>)>>,
        invocation_environments: Mutex<Vec<EnvironmentId>>,
        invocation_expected_fingerprints: Mutex<Vec<Option<AgentFingerprint>>>,
        invocation_session_starts: Mutex<Vec<(AgentId, InvocationStart)>>,
        invocation_session_resumes: Mutex<Vec<(AgentId, ResumeAttach)>>,
        effects: Mutex<Vec<&'static str>>,
        invocation_output: Mutex<AgentInvocationOutput>,
        invocation_error: Mutex<Option<WorkerExecutorError>>,
        metadata_component_revision: Mutex<Option<ComponentRevision>>,
        retained_metadata: Mutex<HashMap<AgentId, ExistingAgent>>,
        standalone_context: Mutex<Option<(EnvironmentIdentity, ToolDeploymentState)>>,
        standalone_pins:
            Mutex<HashMap<AgentId, golem_common::model::oplog::StandaloneToolInvocation>>,
        standalone_inputs: Mutex<HashMap<AgentId, crate::service::worker::AcceptedToolInput>>,
        listed_agents: Mutex<(Option<ScanCursor>, Vec<ExistingAgent>)>,
        file_read_missing: Mutex<bool>,
        file_listing_missing: Mutex<bool>,
        /// The paths of the file reads and listings that reached the executor, in order.
        file_paths: Mutex<Vec<String>>,
        find_calls: std::sync::atomic::AtomicUsize,
        deleted_agent_ids: Mutex<Vec<AgentId>>,
        fingerprint: AgentFingerprint,
        /// The fingerprint of an incarnation that replaced the one of `fingerprint`: the agent
        /// was deleted and created again under the same ID.
        recreated_fingerprint: Mutex<Option<AgentFingerprint>>,
        /// The fingerprint of an incarnation that replaces the current one right after the next
        /// metadata read: the agent is deleted and created again after the worker service checked
        /// it and before the executor reads.
        recreate_after_metadata: Mutex<Option<AgentFingerprint>>,
        oplog_entry_reads: Mutex<Vec<(OplogIndex, Option<ComponentRevision>, ClaimVisibility)>>,
        invocation_summary:
            Mutex<Option<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary>>,
        invocation_caller: Mutex<Option<Caller>>,
        invocation_request_indexes: Mutex<std::collections::VecDeque<u64>>,
        invocation_caller_reads: Mutex<Vec<InvocationCallerRead>>,
        invocation_reads: Mutex<Vec<(AgentId, golem_common::model::InvocationId)>>,
        revert_resolution_error: Mutex<Option<String>>,
        oplog_page_first_index: Mutex<u64>,
        oplog_page_requests: Mutex<Vec<(Option<OplogIndex>, ClaimVisibility)>>,
        oplog_page_error: Mutex<Option<WorkerExecutorError>>,
        metadata_retention_requests: Mutex<Vec<bool>>,
    }

    impl RecordingWorkerClient {
        fn new(invocation_output: AgentInvocationOutput, component_id: ComponentId) -> Self {
            Self {
                component_id,
                metadata_agent_type_name: Mutex::new(Some(AgentTypeName(
                    "weather-agent".to_string(),
                ))),
                metadata_canonical_key: Mutex::new(None),
                created_targets: Mutex::new(Vec::new()),
                invoked_targets: Mutex::new(Vec::new()),
                created_agent_ids: Mutex::new(Vec::new()),
                created_callers: Mutex::new(Vec::new()),
                forked_callers: Mutex::new(Vec::new()),
                updated_callers: Mutex::new(Vec::new()),
                control_requesters: Mutex::new(Vec::new()),
                creating_idempotency_keys: Mutex::new(Vec::new()),
                creating_ignore_already_existing: Mutex::new(Vec::new()),
                metadata_environment_id: Mutex::new(None),
                prepared_agent_ids: Mutex::new(Vec::new()),
                delivered_card_transfers: Mutex::new(Vec::new()),
                invocations: Mutex::new(Vec::new()),
                invocation_inputs: Mutex::new(Vec::new()),
                invocation_modes_and_schedules: Mutex::new(Vec::new()),
                invocation_environments: Mutex::new(Vec::new()),
                invocation_expected_fingerprints: Mutex::new(Vec::new()),
                invocation_session_starts: Mutex::new(Vec::new()),
                invocation_session_resumes: Mutex::new(Vec::new()),
                effects: Mutex::new(Vec::new()),
                invocation_output: Mutex::new(invocation_output),
                invocation_error: Mutex::new(None),
                metadata_component_revision: Mutex::new(None),
                retained_metadata: Mutex::new(HashMap::new()),
                standalone_context: Mutex::new(None),
                standalone_pins: Mutex::new(HashMap::new()),
                standalone_inputs: Mutex::new(HashMap::new()),
                listed_agents: Mutex::new((None, Vec::new())),
                file_read_missing: Mutex::new(false),
                file_listing_missing: Mutex::new(false),
                file_paths: Mutex::new(Vec::new()),
                find_calls: std::sync::atomic::AtomicUsize::new(0),
                deleted_agent_ids: Mutex::new(Vec::new()),
                fingerprint: AgentFingerprint::new(),
                recreated_fingerprint: Mutex::new(None),
                recreate_after_metadata: Mutex::new(None),
                oplog_entry_reads: Mutex::new(Vec::new()),
                invocation_summary: Mutex::new(None),
                invocation_caller: Mutex::new(None),
                invocation_request_indexes: Mutex::new([6].into()),
                invocation_caller_reads: Mutex::new(Vec::new()),
                invocation_reads: Mutex::new(Vec::new()),
                revert_resolution_error: Mutex::new(None),
                oplog_page_first_index: Mutex::new(0),
                oplog_page_requests: Mutex::new(Vec::new()),
                oplog_page_error: Mutex::new(None),
                metadata_retention_requests: Mutex::new(Vec::new()),
            }
        }

        fn with_metadata_component_revision(
            invocation_output: AgentInvocationOutput,
            component_id: ComponentId,
            component_revision: ComponentRevision,
        ) -> Self {
            let client = Self::new(invocation_output, component_id);
            client.set_metadata_component_revision(component_revision);
            client
        }

        fn set_metadata_component_revision(&self, component_revision: ComponentRevision) {
            *self.metadata_component_revision.lock().unwrap() = Some(component_revision);
        }

        /// The fingerprint of the incarnation that this fake executor holds now: the recreated
        /// one, else the first. Like the real executor, it serves an oplog read from whichever
        /// incarnation exists when the read arrives.
        fn current_fingerprint(&self) -> AgentFingerprint {
            self.recreated_fingerprint
                .lock()
                .unwrap()
                .unwrap_or(self.fingerprint)
        }

        /// Fails a read that names another incarnation than the one this fake executor holds, as
        /// the executor fails it.
        fn check_incarnation(
            &self,
            agent_id: &AgentId,
            expected_fingerprint: AgentFingerprint,
        ) -> Result<(), super::WorkerServiceError> {
            if expected_fingerprint != self.current_fingerprint() {
                return Err(WorkerExecutorError::worker_not_found(*agent_id).into());
            }
            Ok(())
        }

        /// A `Log` entry whose message is the fingerprint of the incarnation that served it.
        fn incarnation_entry(
            &self,
            oplog_index: OplogIndex,
        ) -> golem_common::model::oplog::PublicOplogEntryWithIndex {
            golem_common::model::oplog::PublicOplogEntryWithIndex {
                oplog_index,
                attribution: golem_common::model::oplog::PublicOplogEntryAttribution::agent(),
                entry: golem_common::model::oplog::PublicOplogEntry::Log(
                    golem_common::model::oplog::public_oplog_entry::LogParams {
                        timestamp: golem_common::model::Timestamp::now_utc(),
                        invocation_id: None,
                        level: golem_common::model::oplog::LogLevel::Info,
                        context: String::new(),
                        message: self.current_fingerprint().0.to_string(),
                        trace_context: None,
                    },
                ),
            }
        }

        fn set_invocation_output(&self, output: AgentInvocationOutput) {
            *self.invocation_output.lock().unwrap() = output;
        }

        fn record_tool_pin(&self, agent_id: AgentId, start: &InvocationStart) {
            let Some(tool) = start.external_tool.as_ref().filter(|tool| tool.fresh_owner) else {
                return;
            };
            if self.standalone_pins.lock().unwrap().contains_key(&agent_id) {
                return;
            }
            let context = self.standalone_context.lock().unwrap();
            let Some((consumer, state)) = context.as_ref() else {
                return;
            };
            let name = ToolName::try_from(tool.tool_name.as_str()).unwrap();
            let Some(activation) = state
                .declaration_activation(&name, &ToolBindingOwner::Declaration)
                .unwrap()
            else {
                return;
            };
            self.standalone_inputs.lock().unwrap().insert(
                agent_id,
                crate::service::worker::AcceptedToolInput {
                    input: tool.input.clone().unwrap().try_into().unwrap(),
                    stdin: tool.stdin,
                },
            );
            self.standalone_pins.lock().unwrap().insert(
                agent_id,
                golem_common::model::oplog::StandaloneToolInvocation {
                    consumer: consumer.clone(),
                    tool_name: name,
                    command_path: tool.command_path.clone(),
                    invocation_id: start
                        .idempotency_key
                        .as_ref()
                        .unwrap()
                        .value
                        .parse()
                        .unwrap(),
                    caller: start
                        .caller
                        .clone()
                        .map(Caller::try_from)
                        .transpose()
                        .unwrap()
                        .unwrap_or_else(Caller::anonymous),
                    activation,
                },
            );
        }

        /// Whether the standalone tool owner `agent_id` exists: a create or an invocation already
        /// reached it, or the executor reports the invocation it owns.
        fn has_tool_owner(&self, environment_id: EnvironmentId, agent_id: &AgentId) -> bool {
            let reported = self
                .invocation_summary
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|summary| summary.invocation_id)
                .zip(agent_id.type_id())
                .is_some_and(|(invocation_id, type_id)| {
                    AgentId::standalone_tool_invocation(
                        environment_id,
                        type_id,
                        golem_common::model::InvocationId(invocation_id.into()),
                    ) == *agent_id
                });
            reported
                || self.created_agent_ids.lock().unwrap().contains(agent_id)
                || self
                    .invoked_targets
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|target| target.agent_id == *agent_id)
                || self
                    .invocations
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(invoked, _, _)| invoked == agent_id)
                || self
                    .invocation_session_starts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(started, _)| started == agent_id)
        }

        fn created_agent_id(&self) -> AgentId {
            self.created_agent_ids.lock().unwrap()[0]
        }

        fn created_targets(&self) -> Vec<RoutedTarget> {
            self.created_targets.lock().unwrap().clone()
        }

        fn invoked_agent_id(&self) -> AgentId {
            self.invocations.lock().unwrap()[0].0
        }

        fn invoked_targets(&self) -> Vec<RoutedTarget> {
            self.invoked_targets.lock().unwrap().clone()
        }

        fn invocations(&self) -> Vec<(AgentId, IdempotencyKey, InvocationFreshnessDisposition)> {
            self.invocations.lock().unwrap().clone()
        }

        fn invocation_modes_and_schedules(&self) -> Vec<(i32, Option<::prost_types::Timestamp>)> {
            self.invocation_modes_and_schedules.lock().unwrap().clone()
        }

        fn invocation_expected_fingerprints(&self) -> Vec<Option<AgentFingerprint>> {
            self.invocation_expected_fingerprints
                .lock()
                .unwrap()
                .clone()
        }

        fn invocation_environment(&self) -> EnvironmentId {
            self.invocation_environments.lock().unwrap()[0]
        }

        fn invocation_session_start(&self) -> (AgentId, InvocationStart) {
            self.invocation_session_starts.lock().unwrap()[0].clone()
        }

        fn invocation_session_starts(&self) -> Vec<(AgentId, InvocationStart)> {
            self.invocation_session_starts.lock().unwrap().clone()
        }

        fn invocation_session_start_count(&self) -> usize {
            self.invocation_session_starts.lock().unwrap().len()
        }

        fn invocation_session_resume(&self) -> (AgentId, ResumeAttach) {
            self.invocation_session_resumes.lock().unwrap()[0].clone()
        }

        fn invocation_session_resume_count(&self) -> usize {
            self.invocation_session_resumes.lock().unwrap().len()
        }

        fn delivered_card_transfers(&self) -> Vec<RecordedCardTransfer> {
            self.delivered_card_transfers.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkerClient for RecordingWorkerClient {
        async fn relay_awaited_rpc(
            &self,
            _: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
        ) -> WorkerResult<golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result>
        {
            unreachable!("this test does not relay awaited RPCs")
        }

        async fn invocation_handle(
            &self,
            _: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest,
        ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess>
        {
            unreachable!("this test does not observe invocation handles")
        }

        async fn prepare(
            &self,
            target: &RoutedTarget,
            _: HashMap<String, String>,
            _: Vec<AgentConfigEntryDto>,
            _: bool,
            _: AccountId,
            _: EnvironmentId,
            _: AuthCtx,
            _: Option<InvocationContext>,
            _: golem_api_grpc::proto::golem::component::Caller,
            _: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
            _: Option<IdempotencyKey>,
            _: InvocationFreshnessDisposition,
            _: Option<InvocationStart>,
        ) -> WorkerResult<(AgentId, AgentFingerprint)> {
            self.prepared_agent_ids
                .lock()
                .unwrap()
                .push(target.agent_id);
            Ok((target.agent_id, self.fingerprint))
        }

        async fn create(
            &self,
            target: &RoutedTarget,
            _: HashMap<String, String>,
            _: Vec<AgentConfigEntryDto>,
            ignore_already_existing: bool,
            _: AccountId,
            _: EnvironmentId,
            _: AuthCtx,
            _: Option<InvocationContext>,
            caller: golem_api_grpc::proto::golem::component::Caller,
            _ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
            idempotency_key: Option<IdempotencyKey>,
            _: Option<InvocationStart>,
        ) -> WorkerResult<(AgentId, AgentFingerprint)> {
            self.created_callers
                .lock()
                .unwrap()
                .push(Caller::try_from(caller).unwrap());
            self.creating_ignore_already_existing
                .lock()
                .unwrap()
                .push(ignore_already_existing);
            self.created_agent_ids.lock().unwrap().push(target.agent_id);
            self.created_targets.lock().unwrap().push(target.clone());
            self.creating_idempotency_keys
                .lock()
                .unwrap()
                .push(idempotency_key);
            Ok((target.agent_id, self.fingerprint))
        }

        async fn connect(
            &self,
            _: &AgentId,
            _: EnvironmentId,
            _: AccountId,
            _: AuthCtx,
        ) -> WorkerResult<WorkerStream<LogEvent>> {
            unimplemented!()
        }

        async fn delete(
            &self,
            agent_id: &AgentId,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("delete");
            self.deleted_agent_ids.lock().unwrap().push(*agent_id);
            Ok(())
        }

        async fn complete_promise(
            &self,
            _: &golem_common::model::PromiseId,
            _: Vec<u8>,
            _: EnvironmentId,
            _: AuthCtx,
        ) -> WorkerResult<bool> {
            unimplemented!()
        }

        async fn interrupt(
            &self,
            _: &AgentId,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("interrupt");
            Ok(())
        }

        async fn simulate_crash(
            &self,
            _: &AgentId,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            requester: Caller,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("simulate-crash");
            self.control_requesters
                .lock()
                .unwrap()
                .push(("simulate-crash", requester));
            Ok(())
        }

        async fn get_metadata(
            &self,
            agent_id: &AgentId,
            environment_id: EnvironmentId,
            include_retained_start: bool,
            _: AuthCtx,
        ) -> WorkerResult<ExistingAgent> {
            self.effects.lock().unwrap().push("metadata");
            self.metadata_retention_requests
                .lock()
                .unwrap()
                .push(include_retained_start);
            if self
                .metadata_environment_id
                .lock()
                .unwrap()
                .is_some_and(|owner| owner != environment_id)
            {
                return Err(WorkerServiceError::AgentNotFound(*agent_id));
            }
            if let Some(metadata) = self.retained_metadata.lock().unwrap().get(agent_id) {
                let mut metadata = metadata.clone();
                metadata.standalone_tool_input = None;
                return Ok(metadata);
            }
            // A standalone tool owner exists only once a call created it, as on a real executor,
            // and then it is a standalone owner with no agent type. A test primes a conflicting
            // owner through `retained_metadata`.
            let standalone_tool = agent_id
                .type_id()
                .is_some_and(|type_id| STANDALONE_TOOL_TYPE_IDS.contains(&type_id.get()));
            if standalone_tool && !self.has_tool_owner(environment_id, agent_id) {
                return Err(WorkerServiceError::AgentNotFound(*agent_id));
            }
            let canonical_key = self.metadata_canonical_key.lock().unwrap().clone();
            let fingerprint = self.current_fingerprint();
            if let Some(recreated) = self.recreate_after_metadata.lock().unwrap().take() {
                *self.recreated_fingerprint.lock().unwrap() = Some(recreated);
            }
            let pin = self.standalone_pins.lock().unwrap().get(agent_id).cloned();
            match *self.metadata_component_revision.lock().unwrap() {
                Some(component_revision) => Ok(ExistingAgent {
                    component_id: if standalone_tool {
                        pin.as_ref()
                            .and_then(|pin| pin.executable_component().map(|(id, _)| id))
                    } else {
                        Some(self.component_id)
                    },
                    standalone_tool: pin,
                    standalone_tool_input: None,
                    state_oplog_index: OplogIndex::INITIAL,
                    retained_start: include_retained_start.then(|| {
                        OplogIndex::from_u64((*self.oplog_page_first_index.lock().unwrap()).max(1))
                    }),
                    metadata: AgentMetadataDto {
                        agent_id: *agent_id,
                        environment_id,
                        created_by: AccountId(Uuid::new_v4()),
                        env: HashMap::new(),
                        config: Vec::new(),
                        status: AgentStatus::Idle,
                        underlying_status: None,
                        component_revision,
                        retry_count: 0,
                        pending_invocation_count: 0,
                        updates: Vec::new(),
                        created_at: Timestamp::now_utc(),
                        last_error: None,
                        last_error_kind: None,
                        component_size: 0,
                        total_linear_memory_size: 0,
                        exported_resource_instances: Vec::new(),
                        active_plugins: HashSet::new(),
                        skipped_regions: Vec::new(),
                        deleted_regions: Vec::new(),
                        last_oplog_index: OplogIndex::INITIAL,
                        fingerprint,
                        owner_kind: if standalone_tool {
                            OwnerKind::StandaloneTool
                        } else {
                            OwnerKind::ComponentAgent
                        },
                        agent_type_name: agent_id
                            .type_id()
                            .filter(|_| !standalone_tool)
                            .and(self.metadata_agent_type_name.lock().unwrap().clone()),
                        origin: if canonical_key.is_some() {
                            golem_common::model::agent::AgentOrigin::Keyed
                        } else {
                            golem_common::model::agent::AgentOrigin::Created
                        },
                        canonical_key,
                        constructor_parameters: None,
                    },
                }),
                None => Err(WorkerServiceError::AgentNotFound(*agent_id)),
            }
        }

        async fn get_metadata_with_tool_input(
            &self,
            agent_id: &AgentId,
            environment_id: EnvironmentId,
            include_retained_start: bool,
            accepted_tool_input: Option<(AgentFingerprint, golem_common::model::InvocationId)>,
            auth: AuthCtx,
        ) -> WorkerResult<ExistingAgent> {
            let mut existing = self
                .get_metadata(agent_id, environment_id, include_retained_start, auth)
                .await?;
            if let Some((fingerprint, invocation_id)) = accepted_tool_input {
                self.effects.lock().unwrap().push("accepted_tool_input");
                if existing.metadata.fingerprint != fingerprint
                    || existing
                        .standalone_tool
                        .as_ref()
                        .map(|pin| pin.invocation_id)
                        != Some(invocation_id)
                {
                    return Err(WorkerServiceError::AgentNotFound(*agent_id));
                }
                existing.standalone_tool_input =
                    if let Some(retained) = self.retained_metadata.lock().unwrap().get(agent_id) {
                        retained.standalone_tool_input.clone()
                    } else {
                        self.standalone_inputs
                            .lock()
                            .unwrap()
                            .get(agent_id)
                            .cloned()
                    };
            }
            Ok(existing)
        }

        async fn find_metadata(
            &self,
            _: TypeId,
            _: Option<AgentFilter>,
            _: ScanCursor,
            _: u64,
            _: bool,
            page_scan: Option<PageScanRequest>,
            _: EnvironmentId,
            _: AuthCtx,
        ) -> WorkerResult<FoundAgents<ExistingAgent>> {
            self.find_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (cursor, agents) = self.listed_agents.lock().unwrap().clone();
            Ok(FoundAgents {
                cursor,
                agents,
                page_scan: page_scan.map(|request| PageScanGrant {
                    calls: 10,
                    keys: request.keys.min(10_000),
                    millis: request.millis.min(5_000),
                }),
            })
        }

        async fn resume(
            &self,
            _: &AgentId,
            _: bool,
            _: bool,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            requester: Caller,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("resume");
            self.control_requesters
                .lock()
                .unwrap()
                .push(("resume", requester));
            Ok(())
        }

        async fn update(
            &self,
            _: &AgentId,
            _: golem_common::model::agent::AgentUpdateMode,
            _: ComponentRevision,
            _: bool,
            requester: Caller,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> WorkerResult<OplogIndex> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("update");
            self.control_requesters
                .lock()
                .unwrap()
                .push(("update", requester.clone()));
            self.updated_callers.lock().unwrap().push(requester);
            Ok(OplogIndex::INITIAL)
        }

        async fn get_oplog(
            &self,
            agent_id: &AgentId,
            from: Option<OplogIndex>,
            _: Option<OplogCursor>,
            _: u64,
            _: Option<super::OplogRangeRead>,
            claims: ClaimVisibility,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> Result<GetOplogResponse, super::WorkerServiceError> {
            self.effects.lock().unwrap().push(if claims.is_shown() {
                "get-oplog-with-claims"
            } else {
                "get-oplog"
            });
            self.check_incarnation(agent_id, expected_fingerprint)?;
            self.oplog_page_requests
                .lock()
                .unwrap()
                .push((from, claims));
            if let Some(error) = self.oplog_page_error.lock().unwrap().take() {
                return Err(error.into());
            }
            Ok(GetOplogResponse {
                entries: vec![golem_common::model::oplog::PublicOplogPageEntry::Included(
                    self.incarnation_entry(OplogIndex::INITIAL),
                )],
                next: None,
                first_index_in_chunk: *self.oplog_page_first_index.lock().unwrap(),
                last_index: 0,
                scan: None,
            })
        }

        async fn get_oplog_entry(
            &self,
            agent_id: &AgentId,
            oplog_index: OplogIndex,
            component_revision: Option<ComponentRevision>,
            _: Option<golem_common::model::oplog::OplogRevisionScan>,
            _: Option<golem_common::model::oplog::OplogScanAllowance>,
            claims: ClaimVisibility,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> Result<golem_common::model::oplog::PublicOplogEntryRead, super::WorkerServiceError>
        {
            self.oplog_entry_reads
                .lock()
                .unwrap()
                .push((oplog_index, component_revision, claims));
            self.check_incarnation(agent_id, expected_fingerprint)?;
            Ok(golem_common::model::oplog::PublicOplogEntryRead {
                entry: Some(self.incarnation_entry(oplog_index)),
                revision_scan: golem_common::model::oplog::OplogRevisionScan {
                    next_oplog_index: oplog_index,
                    component_revision: component_revision.unwrap_or(ComponentRevision::INITIAL),
                },
                scan: golem_common::model::oplog::OplogScan {
                    limit: golem_common::model::oplog::OplogScanAllowance {
                        entries: 1,
                        millis: 1,
                    },
                    charged_entries: 0,
                    charged_millis: 0,
                    exhausted: false,
                },
            })
        }

        async fn get_agent_log(
            &self,
            agent_id: &AgentId,
            _: Option<OplogCursor>,
            _: u64,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> Result<GetOplogResponse, super::WorkerServiceError> {
            self.effects.lock().unwrap().push("agent-log");
            self.check_incarnation(agent_id, expected_fingerprint)?;
            Ok(GetOplogResponse {
                entries: entity_log_page_entries(),
                next: Some(OplogCursor {
                    next_oplog_index: 7,
                    current_component_revision: 3,
                    query_hash: "log-query".to_string(),
                }),
                first_index_in_chunk: 4,
                last_index: 9,
                scan: None,
            })
        }

        async fn search_oplog(
            &self,
            agent_id: &AgentId,
            _: Option<OplogCursor>,
            _: u64,
            _: String,
            claims: ClaimVisibility,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> Result<GetOplogResponse, super::WorkerServiceError> {
            self.effects.lock().unwrap().push(if claims.is_shown() {
                "search-oplog-with-claims"
            } else {
                "search-oplog"
            });
            self.check_incarnation(agent_id, expected_fingerprint)?;
            Ok(GetOplogResponse {
                entries: vec![golem_common::model::oplog::PublicOplogPageEntry::Included(
                    self.incarnation_entry(OplogIndex::INITIAL),
                )],
                next: None,
                first_index_in_chunk: 0,
                last_index: 0,
                scan: None,
            })
        }

        async fn get_file_system_node(
            &self,
            _: &AgentId,
            path: CanonicalFilePath,
            _: FileReadMode,
            _: EnvironmentId,
            _: AccountId,
            _: AuthCtx,
        ) -> WorkerResult<(FileReadSource, Vec<ComponentFileSystemNode>)> {
            self.effects.lock().unwrap().push("filesystem-node");
            self.file_paths.lock().unwrap().push(path.to_abs_string());
            if *self.file_listing_missing.lock().unwrap() {
                return Err(WorkerServiceError::FileNotFound(path));
            }
            Ok((FileReadSource::Live, Vec::new()))
        }

        async fn get_agent_wallet(
            &self,
            _: &AgentId,
            _: EnvironmentId,
            _: AccountId,
            _: AuthCtx,
        ) -> WorkerResult<Vec<StoredCard>> {
            unimplemented!()
        }

        async fn get_file_contents(
            &self,
            target: &RoutedTarget,
            path: CanonicalFilePath,
            _: FileByteSelection,
            _: FileReadMode,
            _: EnvironmentId,
            _: AccountId,
            _: AuthCtx,
        ) -> WorkerResult<golem_service_base::model::FileReadResponse> {
            self.effects.lock().unwrap().push("file-contents");
            self.file_paths.lock().unwrap().push(path.to_abs_string());
            if *self.file_read_missing.lock().unwrap() {
                return Err(WorkerExecutorError::worker_not_found(target.agent_id).into());
            }
            Ok(golem_service_base::model::FileReadResponse {
                head: FileReadHead::File(golem_common::model::filesystem::FileReadMetadata {
                    total_size: 0,
                    selection: golem_common::model::filesystem::FileReadExtent::Selected {
                        offset: 0,
                        length: 0,
                    },
                    modified_at: None,
                }),
                source: FileReadSource::Live,
                body: Box::pin(futures::stream::empty()),
            })
        }

        async fn activate_plugin(
            &self,
            _: &AgentId,
            _: PluginPriority,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            requester: Caller,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("activate-plugin");
            self.control_requesters
                .lock()
                .unwrap()
                .push(("activate-plugin", requester));
            Ok(())
        }

        async fn deactivate_plugin(
            &self,
            _: &AgentId,
            _: PluginPriority,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            requester: Caller,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("deactivate-plugin");
            self.control_requesters
                .lock()
                .unwrap()
                .push(("deactivate-plugin", requester));
            Ok(())
        }

        async fn fork_worker(
            &self,
            _: &AgentId,
            _: &AgentId,
            _: OplogIndex,
            _: EnvironmentId,
            _: AccountId,
            _: AccountEmail,
            caller: Caller,
            expected_fingerprint: AgentFingerprint,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            self.forked_callers.lock().unwrap().push(caller);
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("fork");
            Ok(())
        }

        async fn revert_worker(
            &self,
            _: &AgentId,
            _: RevertWorkerTarget,
            _: Option<ResolvedRevert>,
            _: EnvironmentId,
            expected_fingerprint: AgentFingerprint,
            requester: Caller,
            _: AuthCtx,
        ) -> WorkerResult<()> {
            assert_eq!(expected_fingerprint, self.fingerprint);
            self.effects.lock().unwrap().push("revert");
            self.control_requesters
                .lock()
                .unwrap()
                .push(("revert", requester));
            Ok(())
        }

        async fn resolve_revert_last_invocations(
            &self,
            _: &AgentId,
            _: u64,
            _: EnvironmentId,
            _: AuthCtx,
        ) -> WorkerResult<ResolvedRevert> {
            if let Some(error) = self.revert_resolution_error.lock().unwrap().clone() {
                return Err(WorkerExecutorError::invalid_request(error).into());
            }
            Ok(ResolvedRevert {
                last_oplog_index: OplogIndex::from_u64(42),
            })
        }

        async fn cancel_invocation(
            &self,
            _: &AgentId,
            _: &golem_common::model::InvocationId,
            _: EnvironmentId,
            requester: Option<Caller>,
            _: AuthCtx,
            expected_fingerprint: Option<AgentFingerprint>,
        ) -> WorkerResult<bool> {
            assert_eq!(expected_fingerprint, Some(self.fingerprint));
            self.effects.lock().unwrap().push("cancel-invocation");
            if let Some(requester) = requester {
                self.control_requesters
                    .lock()
                    .unwrap()
                    .push(("cancel-invocation", requester));
            }
            Ok(true)
        }

        async fn get_invocation(
            &self,
            agent_id: &AgentId,
            invocation_id: &golem_common::model::InvocationId,
            _: EnvironmentId,
            caller_read: InvocationCallerRead,
            _: AuthCtx,
        ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::GetInvocationSuccess>
        {
            self.invocation_reads
                .lock()
                .unwrap()
                .push((*agent_id, *invocation_id));
            self.invocation_caller_reads
                .lock()
                .unwrap()
                .push(caller_read);
            let invocation = self
                .invocation_summary
                .lock()
                .unwrap()
                .clone()
                .filter(|summary| summary.invocation_id == Some(invocation_id.0.into()));
            let caller = self.invocation_caller.lock().unwrap();
            // Each read takes the next request index; the last one stays, as a started
            // invocation keeps its request entry.
            let mut indexes = self.invocation_request_indexes.lock().unwrap();
            let request_index = if indexes.len() > 1 {
                indexes.pop_front()
            } else {
                indexes.front().copied()
            }
            .filter(|_| caller.is_some());
            let claims = match caller_read {
                InvocationCallerRead::Skip => None,
                InvocationCallerRead::Hidden => Some(ClaimVisibility::Hidden),
                InvocationCallerRead::Shown {
                    request_index: authorized,
                } => (Some(authorized) == request_index).then_some(ClaimVisibility::Shown),
            };
            Ok(
                golem_api_grpc::proto::golem::workerexecutor::v1::GetInvocationSuccess {
                    invocation,
                    caller: caller.as_ref().zip(claims).map(|(caller, claims)| {
                        golem_common::model::caller::PublicCaller::new(caller, claims).into()
                    }),
                    request_index,
                },
            )
        }

        async fn list_invocations(
            &self,
            _: &AgentId,
            _: golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsRequest,
            _: EnvironmentId,
            _: AuthCtx,
        ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsSuccess>
        {
            unimplemented!()
        }

        async fn lookup_invocations(
            &self,
            _: &AgentId,
            _: &IdempotencyScope,
            _: &IdempotencyKey,
            operation: Option<String>,
            _: EnvironmentId,
            _: AuthCtx,
        ) -> WorkerResult<Vec<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary>>
        {
            Ok(self
                .invocation_summary
                .lock()
                .unwrap()
                .clone()
                .into_iter()
                .filter(|summary| {
                    operation
                        .as_ref()
                        .is_none_or(|op| summary.operation.as_ref() == Some(op))
                })
                .collect())
        }

        async fn invoke_agent(
            &self,
            target: &RoutedTarget,
            method_name: Option<String>,
            input: Option<golem_common::model::agent::AgentMethodInput>,
            mode: i32,
            schedule_at: Option<::prost_types::Timestamp>,
            request_key: InvocationRequestKey,
            _: Option<IdempotencyKey>,
            _: Option<InvocationContext>,
            freshness_disposition: InvocationFreshnessDisposition,
            _: Vec<AgentConfigEntryDto>,
            environment_id: EnvironmentId,
            _: AccountId,
            _: AuthCtx,
            _: golem_api_grpc::proto::golem::component::Caller,
            _: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
            _: Option<golem_api_grpc::proto::golem::worker::EncodedScopeCard>,
            expected_fingerprint: Option<AgentFingerprint>,
            _requires_own_record: bool,
        ) -> WorkerResult<AgentInvocationOutput> {
            let agent_id = target.agent_id;
            self.invocation_inputs.lock().unwrap().push(input);
            self.invoked_targets.lock().unwrap().push(target.clone());
            self.invocation_expected_fingerprints
                .lock()
                .unwrap()
                .push(expected_fingerprint);
            let idempotency_key = if mode
                == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32
            {
                match &request_key {
                    InvocationRequestKey::External { key, .. }
                    | InvocationRequestKey::Internal(key)
                    | InvocationRequestKey::RouteSession { key, .. } => key.clone(),
                    InvocationRequestKey::Unkeyed(_) => panic!("lookup requires a final key"),
                }
            } else {
                request_key.owner_key(method_name.as_deref().unwrap_or_default())
            };
            self.invocations.lock().unwrap().push((
                agent_id,
                idempotency_key.clone(),
                freshness_disposition,
            ));
            self.invocation_modes_and_schedules
                .lock()
                .unwrap()
                .push((mode, schedule_at));
            self.invocation_environments
                .lock()
                .unwrap()
                .push(environment_id);
            let mut output = self.invocation_output.lock().unwrap().clone();
            output.agent_id = Some(agent_id);
            output
                .idempotency_key
                .get_or_insert(idempotency_key.value.parse().unwrap());
            Ok(output)
        }

        async fn invoke_agent_session(
            &self,
            agent_id: &AgentId,
            mut request: super::InvocationRequestStream,
        ) -> WorkerResult<super::InvocationResponseStream> {
            let first = request
                .next()
                .await
                .expect("worker service should send an invocation control request");
            match first.request {
                Some(invocation_request::Request::Start(start)) => {
                    self.record_tool_pin(*agent_id, &start);
                    self.invocation_session_starts
                        .lock()
                        .unwrap()
                        .push((*agent_id, start))
                }
                Some(invocation_request::Request::ResumeAttach(resume)) => self
                    .invocation_session_resumes
                    .lock()
                    .unwrap()
                    .push((*agent_id, resume)),
                other => panic!("expected invocation start or resume, got {other:?}"),
            }
            Ok(Box::pin(stream::empty()))
        }

        async fn invoke_agent_session_one_shot(
            &self,
            agent_id: &AgentId,
            start: InvocationStart,
        ) -> WorkerResult<AgentInvocationOutput> {
            self.record_tool_pin(*agent_id, &start);
            let key: golem_common::model::InvocationId = if start.mode()
                == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup
                || (start
                    .external_tool
                    .as_ref()
                    .is_some_and(|tool| tool.fresh_owner)
                    && agent_id.type_id().is_some())
            {
                start
                    .idempotency_key
                    .as_ref()
                    .unwrap()
                    .value
                    .parse()
                    .unwrap()
            } else {
                let prepared =
                    InvocationRequestKey::try_from(start.request_key.clone().unwrap()).unwrap();
                let operation = start
                    .external_tool
                    .as_ref()
                    .map(|tool| {
                        golem_common::model::InvocationOperation::tool_operation(
                            &tool.tool_name,
                            &tool.command_path,
                        )
                    })
                    .unwrap_or_else(|| start.method_name.clone().unwrap_or_default());
                prepared
                    .finalize(*agent_id, self.fingerprint, &operation)
                    .id()
            };
            self.invocation_session_starts
                .lock()
                .unwrap()
                .push((*agent_id, start));
            if let Some(error) = self.invocation_error.lock().unwrap().clone() {
                return Err(error.into());
            }
            let mut output = self.invocation_output.lock().unwrap().clone();
            output.agent_id = Some(*agent_id);
            output.idempotency_key.get_or_insert(key);
            Ok(output)
        }

        async fn deliver_card_transfer(
            &self,
            target_agent_id: &AgentId,
            environment_id: EnvironmentId,
            transfer_id: uuid::Uuid,
            source_card_id: CardId,
            card: StoredCard,
            auth_ctx: AuthCtx,
        ) -> WorkerResult<()> {
            self.delivered_card_transfers.lock().unwrap().push((
                *target_agent_id,
                environment_id,
                transfer_id,
                source_card_id,
                card,
                auth_ctx,
            ));
            Ok(())
        }

        async fn process_oplog_entries(
            &self,
            _: &AgentId,
            _: EnvironmentId,
            _: ComponentId,
            _: ComponentRevision,
            _: golem_common::model::InvocationId,
            _: AccountId,
            _: Vec<golem_api_grpc::proto::golem::worker::TypedAgentConfigEntry>,
            _: golem_api_grpc::proto::golem::worker::AgentMetadata,
            _: OplogIndex,
            _: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
            _: AuthCtx,
            _: golem_api_grpc::proto::golem::component::Caller,
        ) -> WorkerResult<()> {
            self.effects.lock().unwrap().push("process-oplog-entries");
            Ok(())
        }
    }

    struct RestHarness {
        worker_service: WorkerService,
        worker_client: Arc<RecordingWorkerClient>,
        registry: Arc<TestRegistryService>,
        agent_type_name: AgentTypeName,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        environment_id: EnvironmentId,
        type_id: TypeId,
    }

    /// The type ID that the test registry assigns to the harness's agent type.
    fn test_type_id() -> TypeId {
        TypeId::try_from(42u32).unwrap()
    }

    /// The deployed-agent-type resolver of a registry.
    fn agent_type_resolver(registry: Arc<dyn RegistryService>) -> Arc<AgentTypeResolver> {
        Arc::new(AgentTypeResolver::new(
            registry,
            1,
            Duration::from_secs(60),
            Duration::from_secs(60),
        ))
    }

    /// The harness's tool `weather`: one subcommand `current`, with the alias `now`.
    fn weather_tool_definition() -> golem_common::schema::tool::Tool {
        use golem_common::schema::tool::{
            CommandBody, CommandIndex, CommandNode, CommandTree, Doc, Tool,
        };
        let body = CommandBody {
            prompt_hint: None,
            positionals: Default::default(),
            options: vec![],
            flags: vec![],
            constraints: vec![],
            stdin: None,
            stdout: None,
            stderr: None,
            result: None,
            errors: vec![],
            annotations: None,
        };
        Tool {
            version: "1.0.0".into(),
            requires_filesystem: false,
            http_mount: None,
            schema: SchemaGraph::empty(),
            commands: CommandTree {
                nodes: vec![
                    CommandNode {
                        name: "weather".into(),
                        aliases: vec![],
                        doc: Doc::default(),
                        http: None,
                        globals: Default::default(),
                        subcommands: vec![CommandIndex(1)],
                        body: None,
                    },
                    CommandNode {
                        name: "current".into(),
                        aliases: vec!["now".into()],
                        doc: Doc::default(),
                        http: None,
                        globals: Default::default(),
                        subcommands: vec![],
                        body: Some(body),
                    },
                ],
            },
        }
    }

    impl RestHarness {
        fn new(mode: AgentMode) -> Self {
            Self::new_with_method_schema(mode, InputSchema::Parameters(vec![]), OutputSchema::Unit)
        }

        fn new_with_output(mode: AgentMode, output_schema: OutputSchema) -> Self {
            Self::new_with_method_schema(mode, InputSchema::Parameters(vec![]), output_schema)
        }

        fn new_with_input(mode: AgentMode, input_schema: InputSchema) -> Self {
            Self::new_with_method_schema(mode, input_schema, OutputSchema::Unit)
        }

        fn new_with_method_schema(
            mode: AgentMode,
            input_schema: InputSchema,
            output_schema: OutputSchema,
        ) -> Self {
            let component_id = ComponentId(Uuid::new_v4());
            let environment_id = EnvironmentId(Uuid::new_v4());
            let account_id = AccountId(Uuid::new_v4());
            let component_revision = ComponentRevision::INITIAL;
            let agent_type_name = AgentTypeName("weather-agent".to_string());
            let mut agent_type = test_agent_type(agent_type_name.clone(), mode);
            agent_type.methods[0].input_schema = input_schema;
            agent_type.methods[0].output_schema = output_schema;
            let component = test_component(
                component_id,
                environment_id,
                account_id,
                component_revision,
                agent_type.clone(),
            );
            let worker_client = Arc::new(RecordingWorkerClient::new(
                AgentInvocationOutput {
                    result: golem_common::model::AgentInvocationResult::AgentInitialization,
                    consumed_fuel: None,
                    invocation_status: None,
                    component_revision: Some(component_revision),
                    agent_id: None,
                    idempotency_key: None,
                    oplog_index: None,
                    agent_fingerprint: None,
                    background_failure: None,
                },
                component_id,
            ));
            *worker_client.metadata_environment_id.lock().unwrap() = Some(environment_id);
            let registry = Arc::new(TestRegistryService {
                removed: false,
                older: Vec::new(),
                provisional_tool_state: None,
                resolved: ResolvedAgentType {
                    registered_agent_type: RegisteredAgentType {
                        type_id: test_type_id(),
                        agent_type,
                        implemented_by: RegisteredAgentTypeImplementer {
                            component_id,
                            component_revision,
                            component_name: component.component_name.0.clone(),
                            account_id: component.account_id,
                            account_email: component.account_email.clone(),
                        },
                    },
                    environment_id,
                    deployment_revision: DeploymentRevision::INITIAL,
                    current_deployment_revision: Some(CurrentDeploymentRevision::INITIAL),
                },
            });
            let agent_resolution_cache = Arc::new(AgentResolutionCache::new(
                registry.clone(),
                1,
                Duration::from_secs(60),
                Duration::from_secs(60),
            ));
            let agent_types = agent_type_resolver(registry.clone());
            let tool_state = crate::service::component::tests::tool_deployment_state(
                &component,
                "weather",
                weather_tool_definition(),
                [
                    ToolBindingOwner::ComponentBaseline { component_id },
                    ToolBindingOwner::AgentType {
                        agent_type_name: agent_type_name.clone(),
                    },
                ],
            );
            *worker_client.standalone_context.lock().unwrap() =
                Some((EnvironmentIdentity::from(&component), tool_state.clone()));

            Self {
                worker_service: WorkerService::new(
                    Arc::new(StaticComponentService {
                        components: vec![component],
                        tool_state: Some(tool_state),
                        tool_queries: Mutex::new(vec![]),
                        revision_gate: Mutex::new(None),
                    }),
                    Arc::new(AllowAllAuthService),
                    Arc::new(NoopLimitService),
                    worker_client.clone(),
                    agent_resolution_cache,
                    agent_types,
                    test_golem_issuer(),
                    crate::service::worker::test_audit::test_audit(),
                ),
                worker_client,
                registry,
                agent_type_name,
                component_id,
                component_revision,
                environment_id,
                type_id: test_type_id(),
            }
        }

        fn new_with_pinned_and_latest_output(
            pinned_output_schema: OutputSchema,
            latest_output_schema: OutputSchema,
        ) -> Self {
            let component_id = ComponentId(Uuid::new_v4());
            let environment_id = EnvironmentId(Uuid::new_v4());
            let account_id = AccountId(Uuid::new_v4());
            let pinned_revision = ComponentRevision::INITIAL;
            let latest_revision = ComponentRevision::new(1).unwrap();
            let agent_type_name = AgentTypeName("weather-agent".to_string());
            let mut pinned_agent_type =
                test_agent_type(agent_type_name.clone(), AgentMode::Durable);
            pinned_agent_type.methods[0].output_schema = pinned_output_schema;
            let mut latest_agent_type =
                test_agent_type(agent_type_name.clone(), AgentMode::Durable);
            latest_agent_type.methods[0].output_schema = latest_output_schema;
            let pinned_component = test_component(
                component_id,
                environment_id,
                account_id,
                pinned_revision,
                pinned_agent_type,
            );
            let latest_component = test_component(
                component_id,
                environment_id,
                account_id,
                latest_revision,
                latest_agent_type.clone(),
            );
            let worker_client = Arc::new(RecordingWorkerClient::with_metadata_component_revision(
                AgentInvocationOutput {
                    result: golem_common::model::AgentInvocationResult::AgentInitialization,
                    consumed_fuel: None,
                    invocation_status: None,
                    component_revision: Some(pinned_revision),
                    agent_id: None,
                    idempotency_key: None,
                    oplog_index: None,
                    agent_fingerprint: None,
                    background_failure: None,
                },
                component_id,
                pinned_revision,
            ));
            *worker_client.metadata_environment_id.lock().unwrap() = Some(environment_id);
            let registry = Arc::new(TestRegistryService {
                removed: false,
                older: Vec::new(),
                provisional_tool_state: None,
                resolved: ResolvedAgentType {
                    registered_agent_type: RegisteredAgentType {
                        type_id: test_type_id(),
                        agent_type: latest_agent_type,
                        implemented_by: RegisteredAgentTypeImplementer {
                            component_id,
                            component_revision: latest_revision,
                            component_name: latest_component.component_name.0.clone(),
                            account_id: latest_component.account_id,
                            account_email: latest_component.account_email.clone(),
                        },
                    },
                    environment_id,
                    deployment_revision: DeploymentRevision::INITIAL,
                    current_deployment_revision: Some(CurrentDeploymentRevision::INITIAL),
                },
            });
            let agent_resolution_cache = Arc::new(AgentResolutionCache::new(
                registry.clone(),
                1,
                Duration::from_secs(60),
                Duration::from_secs(60),
            ));
            let agent_types = agent_type_resolver(registry.clone());

            Self {
                worker_service: WorkerService::new(
                    Arc::new(StaticComponentService {
                        components: vec![pinned_component, latest_component],
                        tool_state: None,
                        tool_queries: Mutex::new(vec![]),
                        revision_gate: Mutex::new(None),
                    }),
                    Arc::new(AllowAllAuthService),
                    Arc::new(NoopLimitService),
                    worker_client.clone(),
                    agent_resolution_cache,
                    agent_types,
                    test_golem_issuer(),
                    crate::service::worker::test_audit::test_audit(),
                ),
                worker_client,
                registry,
                agent_type_name,
                component_id,
                component_revision: latest_revision,
                environment_id,
                type_id: test_type_id(),
            }
        }

        fn set_tool_deployment(&mut self, state: ToolDeploymentState) {
            let mut registry = self.registry.as_ref().clone();
            let registered = &registry.resolved.registered_agent_type;
            let implementer = &registered.implemented_by;
            let identity = EnvironmentIdentity::from(&test_component(
                implementer.component_id,
                self.environment_id,
                implementer.account_id,
                implementer.component_revision,
                registered.agent_type.clone(),
            ));
            *self.worker_client.standalone_context.lock().unwrap() =
                Some((identity, state.clone()));
            registry.provisional_tool_state = Some(state);
            self.registry = Arc::new(registry);
            self.worker_service.agent_types = agent_type_resolver(self.registry.clone());
        }

        /// The constructor `weather-agent()` of the harness's agent type.
        fn constructor(&self) -> ParsedAgentKey {
            ParsedAgentKey::from(self.agent_key())
        }

        fn agent_key(&self) -> AgentKey {
            AgentKey::new(self.agent_type_name.clone(), empty_constructor_parameters()).unwrap()
        }

        /// The ID of the keyed agent `weather-agent()`, derived as the executor derives it.
        fn keyed_agent_id(&self) -> AgentId {
            AgentId::keyed(self.environment_id, self.type_id, &self.agent_key())
        }

        /// The keyed agent `weather-agent()` in the harness's environment.
        fn some_agent_id(&self) -> OwnedAgentId {
            OwnedAgentId::new(self.environment_id, &self.keyed_agent_id())
        }

        /// An agent of the harness's environment with this ID.
        fn owned(&self, agent_id: &AgentId) -> OwnedAgentId {
            OwnedAgentId::new(self.environment_id, agent_id)
        }

        fn create_request(&self, keyed: bool) -> CreateAgentRequest {
            CreateAgentRequest {
                parameters: empty_json_tuple(),
                config: vec![],
                env: HashMap::new(),
                keyed,
            }
        }

        fn invoke_request(&self) -> AgentInvocationRequest {
            AgentInvocationRequest {
                agent_id: None,
                parameters: Some(empty_json_tuple()),
                method: "run".to_string(),
                method_parameters: empty_json_tuple(),
                mode: AgentInvocationMode::Await,
                schedule_at: None,
                expected_fingerprint: None,
            }
        }

        async fn invoke_rest(
            &self,
            request: AgentInvocationRequest,
            idempotency_key: Option<IdempotencyKey>,
            auth: AuthCtx,
        ) -> WorkerResult<crate::api::agents::AgentInvocationResult> {
            self.worker_service
                .invoke_agent_rest(
                    self.environment_id,
                    &self.agent_type_name,
                    request,
                    idempotency_key,
                    auth,
                    Surface::Rest,
                )
                .await
        }

        fn tool_request(&self) -> NativeToolInvocationRequest {
            NativeToolInvocationRequest {
                agent_id: None,
                tool_name: "weather".to_string(),
                command_path: vec!["current".to_string()],
                input: Some(empty_constructor_parameters().try_into().unwrap()),
                mode: NativeToolInvocationMode::Await,
                schedule_at: None,
                env_overlay: Default::default(),
            }
        }

        fn tool_key() -> IdempotencyKey {
            IdempotencyKey::new("native-tool-key".to_string())
        }

        fn public_invocation_start(
            &self,
            idempotency_key: IdempotencyKey,
        ) -> PublicAgentSessionStart {
            PublicAgentSessionStart {
                environment_id: self.environment_id,
                selector: InvocationSelector {
                    application: "weather-app".to_string(),
                    environment: "prod".to_string(),
                    agent_type: self.agent_type_name.0.clone(),
                    target: PublicAgentTarget::Key {
                        constructor_parameters: serde_json::json!({
                            "kind": "record",
                            "value": {"fields": []}
                        }),
                    },
                    method: "run".to_string(),
                },
                config: vec![],
                method_parameters: serde_json::json!({
                    "kind": "record",
                    "value": {"fields": []}
                })
                .try_into()
                .unwrap(),
                idempotency_key: idempotency_key.value,
                attempt_id: Uuid::new_v4(),
            }
        }

        fn public_resume(&self) -> ResumeAttach {
            let agent_id = self.keyed_agent_id();
            ResumeAttach {
                idempotency_key: Some(golem_common::model::InvocationId::new().into()),
                agent_id: Some(agent_id.into()),
                environment_id: Some(self.environment_id.into()),
                attachment_id: Some(Uuid::new_v4().into()),
                attempt_id: Some(Uuid::new_v4().into()),
                expected_callee_fingerprint: Some(self.worker_client.fingerprint.0.into()),
                expected_epoch: 3,
                operation: ResumeOperation::Resume as i32,
                cursors: Vec::new(),
                auth_ctx: Some(AuthCtx::system().into()),
                caller: Some(Default::default()),
            }
        }
    }

    fn test_agent_type(agent_type_name: AgentTypeName, mode: AgentMode) -> AgentTypeSchema {
        AgentTypeSchema {
            kind: golem_common::schema::agent::AgentTypeKind::Regular,
            type_name: agent_type_name,
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
            },
            methods: vec![AgentMethodSchema {
                name: "run".to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
                output_schema: OutputSchema::Unit,
                http_endpoint: vec![HttpEndpointDetails {
                    http_method: golem_common::model::agent::HttpMethod::Method(
                        golem_schema::http::HttpMethod::Get(Default::default()),
                    ),
                    path_suffix: vec![],
                    header_vars: vec![],
                    query_vars: vec![],
                    auth_details: None,
                    cors_options: golem_common::model::agent::CorsOptions {
                        allowed_patterns: vec![],
                    },
                    mode: None,
                    durable_streams: None,
                }],
                read_only: None,
            }],
            dependencies: vec![],
            mode,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config: vec![],
            a2a: None,
        }
    }

    fn test_component(
        component_id: ComponentId,
        environment_id: EnvironmentId,
        account_id: AccountId,
        component_revision: ComponentRevision,
        agent_type: AgentTypeSchema,
    ) -> Component {
        let provision_config = AgentTypeProvisionConfig {
            initial_permissions: PolymorphicCard {
                card_id: CardId::new(),
                parent_ids: Vec::new(),
                lower_positive: Vec::new(),
                lower_negative: Vec::new(),
                upper_positive: Vec::new(),
                upper_negative: Vec::new(),
                created_at: JiffTimestamp::now(),
                expires_at: None,
                system_card: false,
            },
            env: BTreeMap::new(),
            config: Default::default(),
            plugins: vec![InstalledPlugin {
                installation_id: Default::default(),
                installation_name: "test-installation".to_string(),
                environment_plugin_grant_id: Some(EnvironmentPluginGrantId::new()),
                priority: PluginPriority(7),
                parameters: BTreeMap::new(),
                plugin_registration_id: Some(PluginRegistrationId::new()),
                plugin_name: "audit-plugin".to_string(),
                plugin_version: "1.0.0".to_string(),
                oplog_processor_component_id: None,
                oplog_processor_component_revision: None,
                installed_by: golem_common::model::account::AccountId::new(),
            }],
            files: Vec::new(),
        };
        let agent_type_name = agent_type.type_name.clone();
        Component {
            id: component_id,
            revision: component_revision,
            environment_id,
            component_name: ComponentName("weather-component".to_string()),
            hash: Hash::empty(),
            application_id: ApplicationId(environment_id.0),
            account_id,
            account_email: golem_common::model::account::AccountEmail::new("weather@golem"),
            application_name: ApplicationName::try_from("weather-app".to_string()).unwrap(),
            environment_name: EnvironmentName::try_from("prod").unwrap(),
            component_size: 0,
            metadata: ComponentMetadata::from_parts(
                KnownExports::default(),
                vec![],
                vec![agent_type],
                BTreeMap::from([(agent_type_name, provision_config)]),
            ),
            created_at: JiffTimestamp::now(),
            wasm_hash: Hash::empty(),
            package_metadata: None,
            object_store_key: String::new(),
        }
    }

    fn empty_json_tuple() -> ExternalSchemaValue {
        ExternalSchemaValue::try_from(SchemaValue::Record { fields: vec![] }).unwrap()
    }

    fn test_card() -> StoredCard {
        StoredCard::Concrete(Card {
            card_id: CardId::new(),
            parent_ids: vec![],
            lower_positive: vec![],
            lower_negative: vec![],
            upper_positive: vec![],
            upper_negative: vec![],
            created_at: JiffTimestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        })
    }

    fn agent_target(
        agent_id: &AgentId,
        verb: AgentVerb,
        resource: AgentResourcePattern,
    ) -> PermissionTarget {
        PermissionTarget::Agent(ClassPermissionTarget {
            owner: AgentOwnerPattern::Agent {
                account: AccountEmail::new("weather@golem"),
                application: ApplicationName::try_from("weather-app").unwrap(),
                environment: EnvironmentName::try_from("prod").unwrap(),
                component: ComponentName("weather-component".to_string()),
                agent: AgentOwnerLeafPattern::agent(*agent_id, None),
            },
            verb: Some(verb),
            resource,
        })
    }

    fn auth_ctx_with_permissions(positive: Vec<PermissionTarget>) -> AuthCtx {
        AuthCtx::agent_with_effective_surface(
            AccountId::new(),
            AccountEmail::new("caller@golem"),
            EffectiveSurface {
                source_card_ids: Vec::new(),
                lower: vec![GrantSurface {
                    positive,
                    negative: Vec::new(),
                }],
                upper: Vec::new(),
            },
        )
    }

    fn scoped_invocation_auth() -> AuthCtx {
        auth_ctx_with_permissions(vec![
            PermissionTarget::Tool(ClassPermissionTarget {
                owner: golem_common::model::card::owner::ToolOwnerPattern::AnyTools,
                verb: None,
                resource: golem_common::model::card::ToolResourcePattern::AnyInvocation,
            }),
            PermissionTarget::Agent(ClassPermissionTarget {
                owner: AgentOwnerPattern::AnyAgents,
                verb: None,
                resource: AgentResourcePattern::Any,
            }),
            PermissionTarget::Environment(ClassPermissionTarget {
                owner: golem_common::model::card::owner::EnvironmentOwnerPattern::AnyEnvironments,
                verb: Some(golem_common::model::card::EnvironmentVerb::View),
                resource: golem_common::model::card::EnvironmentResourcePattern::Any,
            }),
        ])
    }

    fn oplog_target(agent_id: &AgentId, resource: OplogResourcePattern) -> PermissionTarget {
        PermissionTarget::Oplog(ClassPermissionTarget {
            owner: match agent_target(agent_id, AgentVerb::View, AgentResourcePattern::Empty) {
                PermissionTarget::Agent(target) => target.owner,
                _ => unreachable!(),
            },
            verb: Some(OplogVerb::Read),
            resource,
        })
    }

    fn filesystem_target(agent_id: &AgentId, verb: FilesystemVerb, path: &str) -> PermissionTarget {
        PermissionTarget::Filesystem(ClassPermissionTarget {
            owner: match agent_target(agent_id, AgentVerb::View, AgentResourcePattern::Empty) {
                PermissionTarget::Agent(target) => target.owner.into(),
                _ => unreachable!(),
            },
            verb: Some(verb),
            resource: FilesystemResourcePattern::Path(FilesystemPathPattern::parse(path).unwrap()),
        })
    }

    #[test]
    async fn removed_type_lookup_and_listing_use_retained_declarations() {
        let mut harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        *harness.worker_client.metadata_canonical_key.lock().unwrap() =
            Some(harness.agent_key().to_string());
        let component = harness
            .worker_service
            .component_service
            .get_revision(harness.component_id, harness.component_revision)
            .await
            .unwrap();
        harness.worker_service.agent_types = agent_type_resolver(Arc::new(TestRegistryService {
            removed: true,
            older: Vec::new(),
            provisional_tool_state: None,
            resolved: ResolvedAgentType {
                registered_agent_type: RegisteredAgentType {
                    type_id: harness.type_id,
                    agent_type: component.metadata.agent_types()[0].clone(),
                    implemented_by: RegisteredAgentTypeImplementer {
                        component_id: component.id,
                        component_revision: component.revision,
                        component_name: component.component_name.0.clone(),
                        account_id: component.account_id,
                        account_email: component.account_email.clone(),
                    },
                },
                environment_id: harness.environment_id,
                deployment_revision: DeploymentRevision::INITIAL,
                current_deployment_revision: None,
            },
        }));
        let reference = harness
            .worker_service
            .lookup_agent_rest(
                harness.environment_id,
                &harness.agent_type_name,
                AgentKeyRequest {
                    parameters: empty_json_tuple(),
                },
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(reference.agent_id, harness.keyed_agent_id());
        let existing = harness
            .worker_client
            .get_metadata(
                &reference.agent_id,
                harness.environment_id,
                false,
                AuthCtx::system(),
            )
            .await
            .unwrap();
        *harness.worker_client.listed_agents.lock().unwrap() = (None, vec![existing]);
        let agents = harness
            .worker_service
            .find_metadata(
                harness.environment_id,
                &harness.agent_type_name,
                None,
                None,
                ScanCursor::default(),
                10,
                false,
                None,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap()
            .agents;
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].agent_id, reference.agent_id);
        let mut request = harness.invoke_request();
        request.agent_id = Some(reference.agent_id);
        request.parameters = None;
        let invocation = harness
            .invoke_rest(request.clone(), None, AuthCtx::system())
            .await
            .unwrap();
        assert_eq!(invocation.agent_id, reference.agent_id);
        let wrong_name = harness
            .worker_service
            .invoke_agent_rest(
                harness.environment_id,
                &AgentTypeName("other-agent".into()),
                request,
                None,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await;
        assert!(
            matches!(wrong_name, Err(WorkerServiceError::AgentNotFound(id)) if id == reference.agent_id)
        );
        assert!(
            harness
                .worker_service
                .upsert_agent_rest(
                    harness.environment_id,
                    &harness.agent_type_name,
                    AgentKeyRequest {
                        parameters: empty_json_tuple()
                    },
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .is_err(),
            "creates still require a deployed type"
        );
    }

    #[test]
    async fn component_selection_uses_each_agents_recorded_owner_and_preserves_the_cursor() {
        let mut harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let current_id = AgentId::from_parts(harness.type_id.get(), 1);
        let current = harness
            .worker_client
            .get_metadata(
                &current_id,
                harness.environment_id,
                false,
                AuthCtx::system(),
            )
            .await
            .unwrap();
        let current_component = harness
            .worker_service
            .component_service
            .get_revision(harness.component_id, harness.component_revision)
            .await
            .unwrap();
        let mut previous_component = current_component.clone();
        previous_component.id = ComponentId::new();
        previous_component.component_name = ComponentName("previous-component".into());
        let mut previous = current.clone();
        previous.component_id = Some(previous_component.id);
        previous.metadata.agent_id = AgentId::from_parts(harness.type_id.get(), 2);
        let previous_id = previous.metadata.agent_id;
        harness.worker_service.component_service = Arc::new(StaticComponentService {
            components: vec![current_component, previous_component],
            tool_state: None,
            tool_queries: Mutex::new(vec![]),
            revision_gate: Mutex::new(None),
        });
        let cursor = Some(ScanCursor::new("next-page".into()));
        *harness.worker_client.listed_agents.lock().unwrap() =
            (cursor.clone(), vec![previous, current]);

        for (filter, expected) in [
            (None, vec![previous_id, current_id]),
            (Some("weather-component"), vec![current_id]),
            (Some("previous-component"), vec![previous_id]),
            (Some("another-component"), vec![]),
        ] {
            let FoundAgents {
                cursor: next,
                agents,
                ..
            } = harness
                .worker_service
                .find_metadata(
                    harness.environment_id,
                    &harness.agent_type_name,
                    filter,
                    None,
                    ScanCursor::default(),
                    10,
                    false,
                    None,
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .unwrap();
            assert_eq!(next, cursor);
            assert_eq!(
                agents
                    .into_iter()
                    .map(|agent| agent.agent_id)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    /// A listing for a caller keeps only the rows that today's check of each agent allows. Each row
    /// names the component that the agent records, so an agent of a previous component needs a
    /// grant on that component.
    #[test]
    async fn a_listing_keeps_only_the_rows_that_the_callers_card_allows() {
        let mut harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let allowed_id = AgentId::from_parts(harness.type_id.get(), 1);
        let allowed = harness
            .worker_client
            .get_metadata(
                &allowed_id,
                harness.environment_id,
                false,
                AuthCtx::system(),
            )
            .await
            .unwrap();
        let current_component = harness
            .worker_service
            .component_service
            .get_revision(harness.component_id, harness.component_revision)
            .await
            .unwrap();
        let mut previous_component = current_component.clone();
        previous_component.id = ComponentId::new();
        previous_component.component_name = ComponentName("previous-component".into());
        let mut refused = allowed.clone();
        refused.component_id = Some(previous_component.id);
        refused.metadata.agent_id = AgentId::from_parts(harness.type_id.get(), 2);
        let caller = auth_ctx_with_permissions(vec![
            super::agent_type_check(&current_component, &harness.agent_type_name),
            PermissionTarget::Environment(ClassPermissionTarget {
                owner: golem_common::model::card::owner::EnvironmentOwnerPattern::AnyEnvironments,
                verb: Some(golem_common::model::card::EnvironmentVerb::View),
                resource: golem_common::model::card::EnvironmentResourcePattern::Any,
            }),
        ]);
        harness.worker_service.component_service = Arc::new(StaticComponentService {
            components: vec![current_component, previous_component],
            tool_state: None,
            tool_queries: Mutex::new(vec![]),
            revision_gate: Mutex::new(None),
        });
        *harness.worker_client.listed_agents.lock().unwrap() = (None, vec![refused, allowed]);

        let agents = harness
            .worker_service
            .find_metadata(
                harness.environment_id,
                &harness.agent_type_name,
                None,
                None,
                ScanCursor::default(),
                10,
                false,
                None,
                caller,
                Surface::Rest,
            )
            .await
            .unwrap()
            .agents;
        assert_eq!(
            agents
                .into_iter()
                .map(|agent| agent.agent_id)
                .collect::<Vec<_>>(),
            vec![allowed_id]
        );
    }

    fn http_status(error: WorkerServiceError) -> poem::http::StatusCode {
        use poem::IntoResponse;
        crate::api::common::ApiEndpointError::from(error)
            .into_response()
            .status()
    }

    /// A page takes a "not found" as a type that it scanned nothing of, so a "not found" after
    /// the executor scanned fails a page call instead.
    #[test]
    async fn a_page_call_fails_when_a_listed_agent_has_no_component() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut orphan = harness
            .worker_client
            .get_metadata(
                &AgentId::from_parts(harness.type_id.get(), 1),
                harness.environment_id,
                false,
                AuthCtx::system(),
            )
            .await
            .unwrap();
        orphan.component_id = Some(ComponentId::new());
        *harness.worker_client.listed_agents.lock().unwrap() = (None, vec![orphan]);
        let find = async |page_scan| {
            harness
                .worker_service
                .find_metadata(
                    harness.environment_id,
                    &harness.agent_type_name,
                    None,
                    None,
                    ScanCursor::default(),
                    10,
                    false,
                    page_scan,
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .expect_err("the listed agent has no component")
        };

        let error = find(Some(PageScanRequest::FIRST)).await;
        assert!(
            matches!(error, WorkerServiceError::Internal(_)),
            "{error:?}"
        );
        assert_eq!(
            http_status(error),
            poem::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let error = find(None).await;
        assert!(error.is_not_found(), "{error:?}");
        assert_eq!(http_status(error), poem::http::StatusCode::NOT_FOUND);
    }

    #[test]
    async fn a_page_call_for_a_type_that_the_caller_may_not_view_scans_nothing() {
        let harness = RestHarness::new(AgentMode::Durable);
        let error = harness
            .worker_service
            .find_metadata(
                harness.environment_id,
                &harness.agent_type_name,
                None,
                None,
                ScanCursor::default(),
                10,
                false,
                Some(PageScanRequest::FIRST),
                auth_ctx_with_permissions(vec![]),
                Surface::Rest,
            )
            .await
            .expect_err("the caller may not view the type");
        assert!(error.is_not_found(), "{error:?}");
        assert_eq!(
            harness
                .worker_client
                .find_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn lookup_invocation_requires_view_agent_permission() {
        assert_eq!(
            agent_verb_for_invocation_mode(
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32,
            ),
            AgentVerb::View,
        );
    }

    #[test]
    fn non_lookup_invocation_requires_invoke_agent_permission() {
        assert_eq!(
            agent_verb_for_invocation_mode(
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            ),
            AgentVerb::Invoke,
        );
    }

    #[test]
    fn key_limit_is_not_a_constructor_limit() {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let name = AgentTypeName("Doc".into());
            let mut ty = test_agent_type(name.clone(), mode);
            ty.constructor.input_schema = InputSchema::Parameters(vec![NamedField::user_supplied(
                "body",
                SchemaType::string(),
            )]);
            let env = EnvironmentId::new();
            let component = test_component(
                ComponentId::new(),
                env,
                AccountId::new(),
                ComponentRevision::INITIAL,
                ty.clone(),
            );
            for body in ["a".repeat(10), "a".repeat(520), "é".repeat(260)] {
                let constructor = ParsedAgentKey::new(
                    name.clone(),
                    golem_common::model::agent::typed_constructor_parameters(
                        &ty,
                        SchemaValue::Record {
                            fields: vec![SchemaValue::String(body.clone())],
                        },
                    ),
                );
                if mode == AgentMode::Durable {
                    let keyed = RoutedTarget::keyed(env, test_type_id(), &component, &constructor);
                    assert_eq!(keyed.is_ok(), body.len() == 10);
                    if let Err(error) = keyed {
                        assert!(error.to_string().contains("Agent key is too long"));
                    }
                }
                let routed = RoutedTarget::unkeyed(
                    AgentId::random(test_type_id()),
                    &component,
                    &constructor,
                )
                .expect("a constructor is not a key");
                let (_, wire_constructor, _) = routed.invoke_fields();
                let decoded = ParsedAgentKey::try_from(wire_constructor.unwrap()).unwrap();
                assert_eq!(decoded, constructor);
            }
        }
    }

    #[test]
    async fn explicit_create_requires_any_invoke_grant_and_preserves_the_creating_key() {
        let harness = RestHarness::new(AgentMode::Durable);
        let agent_id = harness.keyed_agent_id();
        let key = IdempotencyKey::fresh();
        for (resource, allowed) in [
            (
                AgentResourcePattern::Method(AgentMethodName("run".to_string())),
                false,
            ),
            (AgentResourcePattern::Any, true),
        ] {
            let result = harness
                .worker_service
                .launch_agent(
                    harness.component_id,
                    harness.agent_key().into(),
                    None,
                    None,
                    false,
                    HashMap::new(),
                    Vec::new(),
                    true,
                    auth_ctx_with_permissions(vec![agent_target(
                        &agent_id,
                        AgentVerb::Invoke,
                        resource,
                    )]),
                    None,
                    Caller::anonymous().into(),
                    None,
                    Some(key.clone()),
                    InvocationFreshnessDisposition::MayExist,
                    None,
                    Surface::Rest,
                )
                .await;
            if allowed {
                let (created, _, fingerprint) = result.unwrap();
                assert_eq!(created, agent_id);
                assert_eq!(fingerprint, harness.worker_client.fingerprint);
            } else {
                assert!(result.is_err());
            }
        }
        assert_eq!(
            *harness
                .worker_client
                .creating_idempotency_keys
                .lock()
                .unwrap(),
            vec![Some(key)],
        );
    }

    #[test]
    async fn preparation_rejects_a_different_creation_method_before_dispatch() {
        let harness = RestHarness::new(AgentMode::Durable);
        let result = harness
            .worker_service
            .launch_agent(
                harness.component_id,
                harness.constructor(),
                None,
                Some("WRONG".into()),
                true,
                HashMap::new(),
                Vec::new(),
                true,
                AuthCtx::system(),
                None,
                Caller::anonymous().into(),
                None,
                None,
                InvocationFreshnessDisposition::MayExist,
                Some(InvocationStart {
                    method_name: Some("run".into()),
                    input: Some(SchemaValue::Record { fields: vec![] }.try_into().unwrap()),
                    ..Default::default()
                }),
                Surface::Rest,
            )
            .await;
        assert!(
            matches!(result, Err(WorkerServiceError::TypeChecker(details)) if details.contains("prepared method"))
        );
        assert!(
            harness
                .worker_client
                .prepared_agent_ids
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(
            harness
                .worker_client
                .created_agent_ids
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    async fn invocation_target_activation_accepts_the_concrete_method_grant_only() {
        let harness = RestHarness::new(AgentMode::Durable);
        let agent_id = harness.keyed_agent_id();
        let run_permission = agent_target(
            &agent_id,
            AgentVerb::Invoke,
            AgentResourcePattern::Method(AgentMethodName("run".to_string())),
        );
        let other_method_permission = agent_target(
            &agent_id,
            AgentVerb::Invoke,
            AgentResourcePattern::Method(AgentMethodName("other".to_string())),
        );
        let key = IdempotencyKey::fresh();
        let launch = |prepare: bool, permission: PermissionTarget, key: Option<IdempotencyKey>| {
            harness.worker_service.launch_agent(
                harness.component_id,
                harness.agent_key().into(),
                None,
                Some("run".to_string()),
                prepare,
                HashMap::new(),
                Vec::new(),
                true,
                auth_ctx_with_permissions(vec![permission]),
                None,
                Caller::anonymous().into(),
                None,
                key,
                InvocationFreshnessDisposition::MayExist,
                None,
                Surface::Rest,
            )
        };

        launch(false, run_permission.clone(), Some(key.clone()))
            .await
            .unwrap();
        launch(true, run_permission, None).await.unwrap();
        assert!(
            launch(false, other_method_permission.clone(), None)
                .await
                .is_err()
        );
        assert!(launch(true, other_method_permission, None).await.is_err());

        assert_eq!(
            harness
                .worker_client
                .created_agent_ids
                .lock()
                .unwrap()
                .as_slice(),
            std::slice::from_ref(&agent_id),
            "denied target activation reached the worker client"
        );
        assert_eq!(
            *harness
                .worker_client
                .creating_idempotency_keys
                .lock()
                .unwrap(),
            vec![Some(key)],
        );
        assert_eq!(
            harness
                .worker_client
                .prepared_agent_ids
                .lock()
                .unwrap()
                .as_slice(),
            std::slice::from_ref(&agent_id),
            "denied prepare reached the worker client"
        );
    }

    #[test]
    async fn cancel_invocation_rejects_raw_request_key() {
        let harness = RestHarness::new(AgentMode::Durable);
        let agent_id = harness.keyed_agent_id();
        let result = harness
            .worker_service
            .cancel_invocation(
                &harness.owned(&agent_id),
                &IdempotencyKey::from("raw-request-key"),
                None,
                None,
                AuthCtx::System,
                Surface::Rest,
            )
            .await;
        assert!(result.unwrap_err().to_string().contains("expected a UUID"));
        assert!(harness.worker_client.effects.lock().unwrap().is_empty());
    }

    #[test]
    async fn service_operations_use_exact_agent_oplog_and_filesystem_resources() {
        let harness = RestHarness::new(AgentMode::Durable);
        // `delete` settles existence with a read before dispatching anything,
        // so the agent has to be there for the delete leg to run at all.
        harness
            .worker_client
            .set_metadata_component_revision(ComponentRevision::INITIAL);
        let agent_id = harness.keyed_agent_id();
        let path = CanonicalFilePath::from_abs_str("/data/report.txt").unwrap();
        let invocation_id = "00000000-0000-0000-0000-000000000001";
        let permissions = vec![
            agent_target(&agent_id, AgentVerb::Delete, AgentResourcePattern::Empty),
            agent_target(&agent_id, AgentVerb::Resume, AgentResourcePattern::Empty),
            agent_target(
                &agent_id,
                AgentVerb::UpdateRevision,
                AgentResourcePattern::Empty,
            ),
            agent_target(&agent_id, AgentVerb::Fork, AgentResourcePattern::Empty),
            oplog_target(&agent_id, OplogResourcePattern::range(Some(5), Some(7))),
            filesystem_target(&agent_id, FilesystemVerb::Stat, path.as_abs_str()),
            filesystem_target(&agent_id, FilesystemVerb::List, path.as_abs_str()),
            filesystem_target(&agent_id, FilesystemVerb::Read, path.as_abs_str()),
            agent_target(
                &agent_id,
                AgentVerb::CancelInvocation,
                AgentResourcePattern::InvocationId(AgentInvocationIdPattern::Uuid(
                    uuid::Uuid::parse_str(invocation_id).unwrap(),
                )),
            ),
        ];
        let auth_ctx = auth_ctx_with_permissions(permissions);
        let owned = harness.owned(&agent_id);

        harness
            .worker_service
            .delete(
                &owned,
                None,
                auth_ctx.clone(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .unwrap();
        harness
            .worker_service
            .resume(
                &owned,
                false,
                false,
                None,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        harness
            .worker_service
            .update(
                &owned,
                AgentUpdateMode::Automatic,
                ComponentRevision::new(1).unwrap(),
                false,
                None,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let fork_target = AgentId::random(harness.type_id);
        assert_eq!(
            harness
                .worker_service
                .fork_worker(
                    &owned,
                    Some(fork_target),
                    OplogIndex::from_u64(4),
                    None,
                    None,
                    auth_ctx.clone(),
                    Surface::Rest,
                )
                .await
                .unwrap(),
            fork_target
        );
        harness
            .worker_service
            .get_oplog(
                &owned,
                Some(OplogIndex::from_u64(5)),
                None,
                3,
                None,
                None,
                ClaimVisibility::Hidden,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        harness
            .worker_service
            .get_file_system_node(
                &owned,
                path.clone(),
                FileReadMode::NewestSnapshot,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let _contents = harness
            .worker_service
            .get_file_contents(
                &owned,
                path,
                FileReadMode::NewestSnapshot,
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert!(
            harness
                .worker_service
                .cancel_invocation(
                    &owned,
                    &IdempotencyKey::new(invocation_id.to_string()),
                    None,
                    None,
                    auth_ctx,
                    Surface::Rest,
                )
                .await
                .unwrap()
        );

        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec![
                "metadata",
                "delete",
                "metadata",
                "resume",
                "metadata",
                "update",
                "metadata",
                "fork",
                "metadata",
                "get-oplog",
                "metadata",
                "filesystem-node",
                "metadata",
                "file-contents",
                "metadata",
                "cancel-invocation",
            ]
        );
    }

    #[test]
    async fn agent_log_reads_need_the_agent_view_permission_not_an_oplog_read() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let read = |auth_ctx: AuthCtx| {
            harness
                .worker_service
                .get_agent_log(&owned, None, 10, None, auth_ctx, Surface::Rest)
        };

        let oplog_reader =
            auth_ctx_with_permissions(vec![oplog_target(&agent_id, OplogResourcePattern::Any)]);
        assert!(
            read(oplog_reader).await.is_err(),
            "an oplog read permission does not cover the recorded output"
        );
        assert!(
            !harness
                .worker_client
                .effects
                .lock()
                .unwrap()
                .contains(&"agent-log"),
            "a denied recorded-output read reached the worker client"
        );

        let viewer = auth_ctx_with_permissions(vec![agent_target(
            &agent_id,
            AgentVerb::View,
            AgentResourcePattern::Empty,
        )]);
        let page = read(viewer).await.unwrap();
        assert!(
            harness
                .worker_client
                .effects
                .lock()
                .unwrap()
                .contains(&"agent-log"),
            "an allowed recorded-output read did not reach the worker client"
        );

        // The view of the agent shows its output, as the live stream does, and not what only an
        // oplog read shows: the attribution of a tool's line, also of a line that the page leaves
        // out, the trace context, and the entries that are not `Log` entries. The page keeps its
        // cursor and the last oplog index, which the unpaged read stops at.
        let page = serde_json::to_value(&page).unwrap();
        let time = serde_json::to_value(
            <golem_common::model::Timestamp as std::str::FromStr>::from_str(ENTITY_LOG_TIME)
                .unwrap(),
        )
        .unwrap();
        let level = serde_json::to_value(golem_common::model::oplog::LogLevel::Warn).unwrap();
        let expected = serde_json::json!({
            "entries": [
                {
                    "type": "Line",
                    "oplogIndex": 4,
                    "timestamp": time,
                    "invocationId": ENTITY_LOG_INVOCATION,
                    "level": level,
                    "context": "tool-context",
                    "message": "hello\n",
                },
                {
                    "type": "Omitted",
                    "oplogIndex": 6,
                    "timestamp": time,
                    "size": 1 << 20,
                },
            ],
            "next": { "nextOplogIndex": 7, "currentComponentRevision": 3, "queryHash": "log-query" },
            "lastIndex": 9,
        });
        assert_eq!(page, expected, "{page:#}");
        let text = page.to_string();
        for oplog_only in ["attribution", "secret-tool", "traceContext", "entryType"] {
            assert!(
                !text.contains(oplog_only),
                "the recorded output shows `{oplog_only}`: {page:#}"
            );
        }
    }

    #[path = "retention/tests.rs"]
    mod retention;

    #[path = "incarnation_race/tests.rs"]
    mod incarnation_race;
    #[path = "self_target/tests.rs"]
    mod self_target;

    #[test]
    async fn oplog_entry_reads_require_permission_for_the_exact_oplog_index() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let auth_ctx = auth_ctx_with_permissions(vec![oplog_target(
            &agent_id,
            OplogResourcePattern::range(Some(6), Some(6)),
        )]);

        let entry = harness
            .worker_service
            .get_oplog_entry(
                &owned,
                OplogIndex::from_u64(6),
                Some(ComponentRevision::new(3).unwrap()),
                None,
                None,
                None,
                ClaimVisibility::Hidden,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(entry.entry.unwrap().oplog_index, OplogIndex::from_u64(6));
        harness
            .worker_service
            .get_oplog_entry(
                &owned,
                OplogIndex::from_u64(6),
                None,
                None,
                None,
                None,
                ClaimVisibility::Shown,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();

        for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
            assert!(
                harness
                    .worker_service
                    .get_oplog_entry(
                        &owned,
                        OplogIndex::from_u64(7),
                        None,
                        None,
                        None,
                        None,
                        claims,
                        auth_ctx.clone(),
                        Surface::Rest,
                    )
                    .await
                    .is_err(),
                "the permission covers only oplog index 6"
            );
        }
        assert_eq!(
            *harness.worker_client.oplog_entry_reads.lock().unwrap(),
            vec![
                (
                    OplogIndex::from_u64(6),
                    Some(ComponentRevision::new(3).unwrap()),
                    ClaimVisibility::Hidden
                ),
                (OplogIndex::from_u64(6), None, ClaimVisibility::Shown),
            ],
            "a denied oplog entry read reached the worker client, or the claims request was lost"
        );
    }

    #[test]
    async fn oplog_page_reads_pass_the_claims_request_after_the_permission_check() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let allowed =
            auth_ctx_with_permissions(vec![oplog_target(&agent_id, OplogResourcePattern::Any)]);
        let denied = auth_ctx_with_permissions(Vec::new());

        for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
            harness
                .worker_service
                .get_oplog(
                    &owned,
                    Some(OplogIndex::INITIAL),
                    None,
                    10,
                    None,
                    None,
                    claims,
                    allowed.clone(),
                    Surface::Rest,
                )
                .await
                .unwrap();
            harness
                .worker_service
                .search_oplog(
                    &owned,
                    None,
                    10,
                    "bob".to_string(),
                    None,
                    claims,
                    allowed.clone(),
                    Surface::Rest,
                )
                .await
                .unwrap();
        }
        for claims in [ClaimVisibility::Hidden, ClaimVisibility::Shown] {
            assert!(
                harness
                    .worker_service
                    .get_oplog(
                        &owned,
                        Some(OplogIndex::INITIAL),
                        None,
                        10,
                        None,
                        None,
                        claims,
                        denied.clone(),
                        Surface::Rest,
                    )
                    .await
                    .is_err()
            );
            assert!(
                harness
                    .worker_service
                    .search_oplog(
                        &owned,
                        None,
                        10,
                        "bob".to_string(),
                        None,
                        claims,
                        denied.clone(),
                        Surface::Rest,
                    )
                    .await
                    .is_err()
            );
        }

        // The worker service also reads the agent's metadata; only the oplog reads count here.
        let oplog_reads = harness
            .worker_client
            .effects
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|effect| effect.contains("oplog"))
            .collect::<Vec<_>>();
        assert_eq!(
            oplog_reads,
            vec![
                "get-oplog",
                "search-oplog",
                "get-oplog-with-claims",
                "search-oplog-with-claims",
            ],
            "a denied oplog read reached the worker client, or the claims request was lost"
        );
    }

    #[test]
    async fn plugin_lifecycle_resolves_and_authorizes_the_concrete_plugin_name() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let resource =
            AgentResourcePattern::PluginName(AgentPluginName("audit-plugin".to_string()));
        let permissions = vec![
            agent_target(&agent_id, AgentVerb::ActivatePlugin, resource.clone()),
            agent_target(&agent_id, AgentVerb::DeactivatePlugin, resource),
        ];
        let auth_ctx = auth_ctx_with_permissions(permissions);

        harness
            .worker_service
            .activate_plugin(
                &owned,
                PluginPriority(7),
                None,
                auth_ctx.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        harness
            .worker_service
            .deactivate_plugin(&owned, PluginPriority(7), None, auth_ctx, Surface::Rest)
            .await
            .unwrap();
        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec![
                "metadata",
                "activate-plugin",
                "metadata",
                "deactivate-plugin"
            ]
        );

        let wrong_permission = agent_target(
            &agent_id,
            AgentVerb::ActivatePlugin,
            AgentResourcePattern::PluginName(AgentPluginName("other-plugin".to_string())),
        );
        assert!(
            harness
                .worker_service
                .activate_plugin(
                    &owned,
                    PluginPriority(7),
                    None,
                    auth_ctx_with_permissions(vec![wrong_permission]),
                    Surface::Rest,
                )
                .await
                .is_err()
        );
        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec![
                "metadata",
                "activate-plugin",
                "metadata",
                "deactivate-plugin",
                "metadata"
            ],
            "denied plugin activation reached the activation backend"
        );
    }

    #[test]
    async fn revert_uses_the_concrete_cutoff_for_index_and_count_targets() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let cutoff = OplogIndex::from_u64(42);
        let exact_permission = agent_target(
            &agent_id,
            AgentVerb::Revert,
            AgentResourcePattern::OplogIndex(cutoff.into()),
        );

        harness
            .worker_service
            .revert_worker(
                &owned,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: cutoff,
                }),
                None,
                auth_ctx_with_permissions(vec![exact_permission.clone()]),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .unwrap();
        harness
            .worker_service
            .revert_worker(
                &owned,
                RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                    number_of_invocations: 1,
                }),
                None,
                auth_ctx_with_permissions(vec![exact_permission]),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .unwrap();

        assert!(
            harness
                .worker_service
                .revert_worker(
                    &owned,
                    RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                        number_of_invocations: 1,
                    }),
                    None,
                    auth_ctx_with_permissions(vec![agent_target(
                        &agent_id,
                        AgentVerb::Revert,
                        AgentResourcePattern::OplogIndex(OplogIndex::from_u64(41).into()),
                    )]),
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await
                .is_err(),
            "count-based revert authorization used a target other than the resolved cutoff"
        );

        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec!["metadata", "revert", "metadata", "revert", "metadata"]
        );
    }

    #[test]
    async fn a_failed_count_revert_resolution_is_denied_to_an_unauthorized_caller() {
        let harness = RestHarness::new(AgentMode::Durable);
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let unauthorized = auth_ctx_with_permissions(vec![]);
        let target = || {
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 1000,
            })
        };

        let missing = harness
            .worker_service
            .revert_worker(
                &owned,
                target(),
                None,
                unauthorized.clone(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await;
        assert!(
            matches!(missing, Err(WorkerServiceError::AgentAccessDenied { .. })),
            "missing agent: {missing:?}"
        );

        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        *harness
            .worker_client
            .revert_resolution_error
            .lock()
            .unwrap() = Some("Could not find 1000 invocations to revert".to_string());
        let existing = harness
            .worker_service
            .revert_worker(
                &owned,
                target(),
                None,
                unauthorized,
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await;
        assert!(
            matches!(existing, Err(WorkerServiceError::AgentAccessDenied { .. })),
            "an unauthorized caller learns that the agent exists: {existing:?}"
        );

        let authorized = harness
            .worker_service
            .revert_worker(
                &owned,
                target(),
                None,
                AuthCtx::system(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await;
        assert!(
            matches!(authorized, Err(WorkerServiceError::GolemError(_))),
            "an authorized caller sees the resolution failure: {authorized:?}"
        );
    }

    #[test]
    async fn card_transfer_delivery_is_system_only_and_preserves_retry_identity() {
        let harness = RestHarness::new(AgentMode::Durable);
        let target_agent_id = AgentId::random(harness.type_id);
        let transfer_id = Uuid::new_v4();
        let source_card_id = CardId::new();
        let card = test_card();

        for _ in 0..2 {
            harness
                .worker_service
                .deliver_card_transfer(
                    &target_agent_id,
                    harness.environment_id,
                    transfer_id,
                    source_card_id,
                    card.clone(),
                    AuthCtx::System,
                )
                .await
                .unwrap();
        }

        assert_eq!(
            harness.worker_client.delivered_card_transfers(),
            vec![
                (
                    target_agent_id,
                    harness.environment_id,
                    transfer_id,
                    source_card_id,
                    card.clone(),
                    AuthCtx::System,
                ),
                (
                    target_agent_id,
                    harness.environment_id,
                    transfer_id,
                    source_card_id,
                    card.clone(),
                    AuthCtx::System,
                ),
            ]
        );

        let non_system_auth = AuthCtx::agent_with_effective_surface(
            AccountId::new(),
            AccountEmail::new("caller@golem"),
            EffectiveSurface::default(),
        );
        assert!(
            harness
                .worker_service
                .deliver_card_transfer(
                    &target_agent_id,
                    harness.environment_id,
                    transfer_id,
                    source_card_id,
                    card,
                    non_system_auth,
                )
                .await
                .is_err()
        );
        assert_eq!(
            harness.worker_client.delivered_card_transfers().len(),
            2,
            "a non-system request must not reach the executor client"
        );
    }

    #[test]
    async fn oplog_processor_dispatch_is_system_only() {
        let harness = RestHarness::new(AgentMode::Durable);
        let target_agent_id = AgentId::random_reserved();

        harness
            .worker_service
            .process_oplog_entries(
                &target_agent_id,
                harness.environment_id,
                harness.component_id,
                harness.component_revision,
                golem_common::model::InvocationId::new(),
                AccountId::new(),
                Vec::new(),
                golem_api_grpc::proto::golem::worker::AgentMetadata::default(),
                OplogIndex::INITIAL,
                Vec::new(),
                AuthCtx::System,
                Caller::anonymous().into(),
            )
            .await
            .unwrap();

        let non_system_auth = AuthCtx::agent_with_effective_surface(
            AccountId::new(),
            AccountEmail::new("caller@golem"),
            EffectiveSurface::default(),
        );
        assert!(
            harness
                .worker_service
                .process_oplog_entries(
                    &target_agent_id,
                    harness.environment_id,
                    harness.component_id,
                    harness.component_revision,
                    golem_common::model::InvocationId::new(),
                    AccountId::new(),
                    Vec::new(),
                    golem_api_grpc::proto::golem::worker::AgentMetadata::default(),
                    OplogIndex::INITIAL,
                    Vec::new(),
                    non_system_auth,
                    Caller::anonymous().into(),
                )
                .await
                .is_err()
        );
        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec!["process-oplog-entries"],
            "a non-system request must not reach the executor client"
        );
    }

    #[test]
    async fn mounted_files_lookup_existing_key_and_id_without_creation() {
        for id_binding in [false, true] {
            for state in [
                "existing",
                "retained-owner",
                "missing",
                "deleted-during-read",
                "wrong-environment",
                "wrong-type",
                "key-collision",
            ] {
                let mut harness = RestHarness::new(AgentMode::Durable);
                let mut route_component_id = harness.component_id;
                if state == "retained-owner" {
                    let original = harness
                        .worker_service
                        .component_service
                        .get_current_by_id(harness.component_id)
                        .await
                        .unwrap();
                    let mut current = original.clone();
                    current.id = ComponentId::new();
                    route_component_id = current.id;
                    harness.worker_service.agent_types =
                        agent_type_resolver(Arc::new(TestRegistryService {
                            removed: false,
                            older: Vec::new(),
                            provisional_tool_state: None,
                            resolved: ResolvedAgentType {
                                registered_agent_type: RegisteredAgentType {
                                    type_id: harness.type_id,
                                    agent_type: current.metadata.agent_types()[0].clone(),
                                    implemented_by: RegisteredAgentTypeImplementer {
                                        component_id: current.id,
                                        component_revision: current.revision,
                                        component_name: current.component_name.0.clone(),
                                        account_id: current.account_id,
                                        account_email: current.account_email.clone(),
                                    },
                                },
                                environment_id: harness.environment_id,
                                deployment_revision: DeploymentRevision::INITIAL,
                                current_deployment_revision: Some(
                                    CurrentDeploymentRevision::INITIAL,
                                ),
                            },
                        }));
                    harness.worker_service.component_service = Arc::new(StaticComponentService {
                        components: vec![original, current],
                        tool_state: None,
                        tool_queries: Mutex::new(vec![]),
                        revision_gate: Mutex::new(None),
                    });
                }
                if state != "missing" {
                    harness
                        .worker_client
                        .set_metadata_component_revision(harness.component_revision);
                }
                if state == "wrong-environment" {
                    *harness
                        .worker_client
                        .metadata_environment_id
                        .lock()
                        .unwrap() = Some(EnvironmentId::new());
                }
                if state == "wrong-type" {
                    *harness
                        .worker_client
                        .metadata_agent_type_name
                        .lock()
                        .unwrap() = Some(AgentTypeName("other".into()));
                }
                *harness.worker_client.file_read_missing.lock().unwrap() =
                    state == "deleted-during-read";
                *harness.worker_client.metadata_canonical_key.lock().unwrap() =
                    Some(if matches!(state, "key-collision" | "wrong-type") {
                        "another-key".into()
                    } else {
                        harness.agent_key().to_string()
                    });
                let constructor = harness.constructor();
                let result = harness
                    .worker_service
                    .read_mounted_file(
                        route_component_id,
                        &harness.agent_type_name,
                        (!id_binding).then_some(&constructor),
                        if id_binding {
                            AgentBinding::Id(harness.keyed_agent_id())
                        } else {
                            AgentBinding::Constructor
                        },
                        "/public/file.txt",
                        FileByteSelection::Full,
                        harness.environment_id,
                        AccountId::new(),
                        Surface::Rest,
                    )
                    .await;
                let readable = matches!(state, "existing" | "retained-owner")
                    || (id_binding && state == "key-collision");
                assert_eq!(
                    result.is_ok(),
                    readable,
                    "{state}, ID binding: {id_binding}"
                );
                if state == "key-collision" && !id_binding {
                    assert!(matches!(
                        &result,
                        Err(WorkerServiceError::GolemError(WorkerExecutorError::AgentKeyCollision {
                            agent_id,
                            requested_key,
                        })) if *agent_id == harness.keyed_agent_id()
                            && requested_key == &harness.agent_key().to_string()
                    ));
                } else if !readable {
                    assert!(
                        matches!(result, Err(WorkerServiceError::AgentNotFound(_))),
                        "{state}"
                    );
                }
                assert_eq!(
                    harness
                        .worker_client
                        .effects
                        .lock()
                        .unwrap()
                        .contains(&"file-contents"),
                    readable || state == "deleted-during-read"
                );
                assert!(harness.worker_client.created_targets().is_empty());
                assert!(harness.worker_client.invoked_targets().is_empty());
            }
        }
    }

    #[test]
    async fn a_mounted_read_decides_on_the_escaped_path_and_sends_the_raw_path() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        *harness.worker_client.metadata_canonical_key.lock().unwrap() =
            Some(harness.agent_key().to_string());
        let constructor = harness.constructor();
        // A mounted route takes the raw path, so its asterisk is file name text. The
        // permission of the read names the file by its escaped form, in which the asterisk is
        // not a wildcard.
        let paths = ["/public/a*b.log", "/public/*", "/public/plain.txt"];

        for raw in paths {
            harness
                .worker_service
                .read_mounted_file(
                    harness.component_id,
                    &harness.agent_type_name,
                    Some(&constructor),
                    AgentBinding::Constructor,
                    raw,
                    FileByteSelection::Full,
                    harness.environment_id,
                    AccountId::new(),
                    Surface::HttpRoute,
                )
                .await
                .unwrap();
        }

        assert_eq!(
            *harness.worker_client.file_paths.lock().unwrap(),
            paths.map(str::to_string)
        );
        let decided = harness
            .worker_service
            .decisions
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request.operation.name()
                    == golem_common::model::authority::CatalogOperation::ReadFile
            })
            .flat_map(|request| request.operation.parts().to_vec())
            .map(|part| part.resource)
            .collect::<Vec<_>>();
        assert_eq!(
            decided,
            ["/public/a\\*b.log", "/public/\\*", "/public/plain.txt"]
                .map(|escaped| golem_common::model::authority::Resource::Path(escaped.to_string()))
        );
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn mounted_create_keeps_its_resolved_component_across_a_deployment_change() {
        use crate::service::component::tests::{LookupGate, TestRegistry};

        let mut harness = RestHarness::new(AgentMode::Durable);
        let original = harness
            .worker_service
            .component_service
            .get_current_by_id(harness.component_id)
            .await
            .unwrap();
        let mut replacement = original.clone();
        replacement.id = ComponentId::new();
        let registered = |component: &Component| RegisteredAgentType {
            type_id: harness.type_id,
            agent_type: component.metadata.agent_types()[0].clone(),
            implemented_by: RegisteredAgentTypeImplementer {
                component_id: component.id,
                component_revision: component.revision,
                component_name: component.component_name.0.clone(),
                account_id: component.account_id,
                account_email: component.account_email.clone(),
            },
        };
        let registry = Arc::new(TestRegistry::new(
            vec![original.clone(), replacement.clone()],
            Some(original.clone()),
        ));
        *registry.deployed_agent_type.lock().unwrap() = Some(registered(&original));
        let resolver = Arc::new(AgentTypeResolver::new(
            registry.clone(),
            1,
            Duration::from_secs(60),
            Duration::from_secs(60),
        ));
        harness.worker_service.agent_types = resolver.clone();
        let gate = LookupGate::new();
        harness.worker_service.component_service = Arc::new(StaticComponentService {
            components: vec![original.clone(), replacement.clone()],
            tool_state: None,
            tool_queries: Mutex::new(Vec::new()),
            revision_gate: Mutex::new(Some(gate.clone())),
        });
        let creation = harness.worker_service.create_mounted_agent(
            harness.component_id,
            harness.environment_id,
            &harness.agent_type_name,
            harness.create_request(false),
            None,
            Caller::anonymous(),
            Surface::Rest,
        );
        let deploy = async {
            gate.started.acquire().await.unwrap().forget();
            *registry.deployed_agent_type.lock().unwrap() = Some(registered(&replacement));
            resolver
                .invalidate_environment(harness.environment_id)
                .await;
            gate.release.add_permits(1);
        };
        let (result, ()) = tokio::join!(creation, deploy);
        let reference = result.unwrap();
        let targets = harness.worker_client.created_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].component_id(), Some(original.id));
        assert_eq!(targets[0].agent_id, reference.agent_id);
        assert_ne!(targets[0].component_id(), Some(replacement.id));
        assert_eq!(
            *harness.worker_client.created_callers.lock().unwrap(),
            vec![Caller::anonymous()]
        );
    }

    /// A create route gives the worker service the caller of the verified session. That caller
    /// is the scope of the route's idempotency key: a signed-in caller's retry names the first
    /// agent, another caller gets another agent, and an anonymous caller has no scope.
    #[test]
    async fn a_create_route_scopes_the_idempotency_key_by_its_caller() {
        use golem_common::model::Timestamp;
        use golem_common::model::caller::{Claims, Pair, UserPrincipal};

        let harness = RestHarness::new(AgentMode::Durable);
        let key = IdempotencyKey::new("create-key".to_string());
        let user = |subject: &str| {
            Caller::entry(Principal::User(UserPrincipal {
                pair: Pair::new("https://idp.example", subject),
                claims: Claims::from_json(format!(r#"{{"sub":"{subject}"}}"#)).unwrap(),
                authenticated_at: "2026-01-02T03:04:05.678Z".parse::<Timestamp>().unwrap(),
            }))
        };
        let create = |caller: Caller| {
            let harness = &harness;
            let key = key.clone();
            async move {
                harness
                    .worker_service
                    .create_mounted_agent(
                        harness.component_id,
                        harness.environment_id,
                        &harness.agent_type_name,
                        harness.create_request(false),
                        Some(key),
                        caller,
                        Surface::HttpRoute,
                    )
                    .await
                    .unwrap()
                    .agent_id
            }
        };

        let of_alice = create(user("alice")).await;
        assert_eq!(
            of_alice,
            AgentId::idempotent_create(
                harness.environment_id,
                test_type_id(),
                &IdempotencyScope::of(&user("alice")).expect("a user has a pair"),
                &key,
            )
        );
        assert_eq!(of_alice, create(user("alice")).await);
        assert_ne!(of_alice, create(user("bob")).await);
        assert_ne!(
            create(Caller::anonymous()).await,
            create(Caller::anonymous()).await
        );
    }

    #[test]
    fn card_transfer_wire_payload_preserves_authority_resource_kind() {
        let agent_id = AgentId::from_parts(7, 1);
        let permission: PermissionPattern = format!(
            "agent(acme/shop/prod/cart/{agent_id}) @ acme/shop/prod/cart/{agent_id} : activate-plugin : plugin-a"
        )
        .parse()
        .unwrap();

        let card = StoredCard::Concrete(Card {
            card_id: CardId::new(),
            parent_ids: vec![],
            lower_positive: vec![permission],
            lower_negative: vec![],
            upper_positive: vec![],
            upper_negative: vec![],
            created_at: JiffTimestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        });

        let wire_payload = desert_rust::serialize_to_byte_vec(&card).unwrap();
        let decoded: StoredCard = desert_rust::deserialize(&wire_payload).unwrap();

        assert_eq!(decoded, card, "the transfer payload must preserve the card");
    }

    #[test]
    async fn rest_fork_defaults_to_the_account_caller() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let auth = AuthCtx::system();
        let source = harness.owned(&harness.keyed_agent_id());
        let target = AgentId::random(harness.type_id);

        harness
            .worker_service
            .fork_worker(
                &source,
                Some(target),
                OplogIndex::from_u64(4),
                None,
                None,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let explicit = Caller::anonymous();
        harness
            .worker_service
            .fork_worker(
                &source,
                Some(target),
                OplogIndex::from_u64(4),
                Some(explicit.clone()),
                None,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let callers = harness.worker_client.forked_callers.lock().unwrap().clone();
        assert_eq!(
            callers,
            vec![harness.worker_service.rest_caller(&auth), explicit]
        );
        assert!(matches!(callers[0].original, Principal::Account(_)));
    }

    #[test]
    async fn rest_update_sends_the_account_caller() {
        let harness = RestHarness::new(AgentMode::Durable);
        let auth = AuthCtx::system();
        // The executor knows the agent, so the update reaches it.
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.owned(&harness.keyed_agent_id());

        for mode in [AgentUpdateMode::Automatic, AgentUpdateMode::Manual] {
            harness
                .worker_service
                .update(
                    &agent_id,
                    mode,
                    ComponentRevision::new(1).unwrap(),
                    false,
                    None,
                    None,
                    auth.clone(),
                    Surface::Rest,
                )
                .await
                .unwrap();
        }

        let requesters = harness
            .worker_client
            .updated_callers
            .lock()
            .unwrap()
            .clone();
        let account = harness.worker_service.rest_caller(&auth);
        assert_eq!(requesters, vec![account.clone(), account]);
        assert!(matches!(requesters[0].original, Principal::Account(_)));
    }

    #[test]
    async fn update_keeps_the_given_requester() {
        let harness = RestHarness::new(AgentMode::Durable);
        // The executor knows the agent, so the update reaches it.
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.owned(&harness.keyed_agent_id());
        let requester = harness.worker_service.rest_caller(&AuthCtx::system());
        let requester = Caller {
            original: requester.original,
            immediate: Principal::Anonymous,
            tokens: Vec::new(),
        };

        harness
            .worker_service
            .update(
                &agent_id,
                AgentUpdateMode::Automatic,
                ComponentRevision::new(1).unwrap(),
                false,
                None,
                Some(requester.clone()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        assert_eq!(
            harness
                .worker_client
                .updated_callers
                .lock()
                .unwrap()
                .clone(),
            vec![requester]
        );
    }

    /// The surface of `positive` for an account, as `auth_ctx_with_permissions` builds it.
    fn surface(positive: Vec<PermissionTarget>) -> EffectiveSurface {
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive,
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        }
    }

    /// Every permission on every agent, and the view of every environment.
    fn every_agent_permission() -> Vec<PermissionTarget> {
        vec![
            PermissionTarget::Agent(ClassPermissionTarget {
                owner: AgentOwnerPattern::AnyAgents,
                verb: None,
                resource: AgentResourcePattern::Any,
            }),
            PermissionTarget::Environment(ClassPermissionTarget {
                owner: golem_common::model::card::owner::EnvironmentOwnerPattern::AnyEnvironments,
                verb: Some(golem_common::model::card::EnvironmentVerb::View),
                resource: golem_common::model::card::EnvironmentResourcePattern::Any,
            }),
        ]
    }

    /// `admin` acting as `target`, with `target`'s surface.
    fn impersonating(
        admin: AccountId,
        target: AccountId,
        positive: Vec<PermissionTarget>,
    ) -> AuthCtx {
        AuthCtx::admin_impersonation(
            admin,
            target,
            AccountEmail::new("target@golem"),
            BTreeSet::new(),
            golem_common::model::plan::PlanId::new(),
            surface(positive),
        )
    }

    /// The caller that an account token of `account_id` names, written out field by field.
    fn account_caller(harness: &RestHarness, account_id: AccountId) -> Caller {
        let principal = Principal::Account(golem_common::model::caller::AccountPrincipal {
            issuer: harness.worker_service.golem_issuer.to_string(),
            account_id,
            authentication: golem_common::model::caller::AccountAuthentication::ApiToken,
        });
        Caller {
            original: principal.clone(),
            immediate: principal,
            tokens: Vec::new(),
        }
    }

    /// The controls, in this order: simulate-crash, resume, update, activate and deactivate a
    /// plugin, revert, cancel by key, and cancel by invocation ID.
    const CONTROLS: [&str; 8] = [
        "simulate-crash",
        "resume",
        "update",
        "activate-plugin",
        "deactivate-plugin",
        "revert",
        "cancel-invocation",
        "cancel-invocation",
    ];

    /// Sends every control of `CONTROLS` on the harness's agent with `auth`, and returns the
    /// decision requests that each control made.
    async fn send_every_control(
        harness: &RestHarness,
        auth: AuthCtx,
    ) -> Vec<Vec<golem_common::model::authority::AuthorizationRequest>> {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationKind, InvocationLifecycleState,
        };
        let agent_id = harness.keyed_agent_id();
        let owned = harness.owned(&agent_id);
        let service = &harness.worker_service;
        let mut decisions = Vec::new();
        let mut decided = |service: &WorkerService| {
            let made = std::mem::take(&mut *service.decisions.lock().unwrap());
            assert!(!made.is_empty(), "a control made no decision");
            decisions.push(made);
        };
        service.decisions.lock().unwrap().clear();

        service
            .simulate_crash(
                &owned,
                None,
                auth.clone(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .unwrap();
        decided(service);
        service
            .resume(
                &owned,
                false,
                false,
                None,
                None,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        decided(service);
        service
            .update(
                &owned,
                AgentUpdateMode::Automatic,
                ComponentRevision::new(1).unwrap(),
                false,
                None,
                None,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        decided(service);
        service
            .activate_plugin(&owned, PluginPriority(7), None, auth.clone(), Surface::Rest)
            .await
            .unwrap();
        decided(service);
        service
            .deactivate_plugin(&owned, PluginPriority(7), None, auth.clone(), Surface::Rest)
            .await
            .unwrap();
        decided(service);
        service
            .revert_worker(
                &owned,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: OplogIndex::from_u64(42),
                }),
                None,
                auth.clone(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .unwrap();
        decided(service);
        let by_key = golem_common::model::InvocationId(Uuid::new_v4());
        service
            .cancel_invocation(
                &owned,
                &IdempotencyKey::new(by_key.0.to_string()),
                None,
                None,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        decided(service);
        let by_id = golem_common::model::InvocationId(Uuid::new_v4());
        *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
            by_id,
            InvocationLifecycleState::Pending,
            InvocationKind::Method,
            None,
        ));
        service
            .cancel_invocation_by_id(
                harness.environment_id,
                &golem_common::model::OwnedInvocationId::new(agent_id, by_id),
                auth,
                Surface::Rest,
            )
            .await
            .unwrap();
        decided(service);
        decisions
    }

    /// The controls that reached the executor since the last call, with their requesters.
    fn take_control_requesters(harness: &RestHarness) -> Vec<(&'static str, Caller)> {
        std::mem::take(&mut *harness.worker_client.control_requesters.lock().unwrap())
    }

    /// The worker service's own interrupt and cancel ask as `AuthCtx::System` and name no
    /// caller, as the cleanup of an unfinished HTTP session does. They reach the executor
    /// without a requester, so their effects name none. The interrupt is no management
    /// operation: it makes no decision.
    #[test]
    async fn the_services_own_interrupt_and_cancel_send_no_requester() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let owned = harness.owned(&harness.keyed_agent_id());
        let service = &harness.worker_service;
        harness.worker_client.effects.lock().unwrap().clear();
        service.decisions.lock().unwrap().clear();

        service.interrupt(&owned).await.unwrap();
        service
            .cancel_invocation(
                &owned,
                &IdempotencyKey::new(Uuid::new_v4().to_string()),
                None,
                None,
                AuthCtx::System,
                Surface::HttpRoute,
            )
            .await
            .unwrap();

        let effects = harness
            .worker_client
            .effects
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|effect| *effect != "metadata")
            .collect::<Vec<_>>();
        assert_eq!(effects, vec!["interrupt", "cancel-invocation"]);
        assert!(take_control_requesters(&harness).is_empty());
        let operations = service
            .decisions
            .lock()
            .unwrap()
            .iter()
            .map(|decision| decision.operation.name())
            .collect::<Vec<_>>();
        assert_eq!(
            operations,
            vec![golem_common::model::authority::CatalogOperation::CancelInvocation]
        );
    }

    /// Every control carries the acting account to the executor: the user's own account, and
    /// under admin impersonation the admin's account, not the impersonated one. The requester is
    /// the caller of each decision of the control, and the impersonated account's authority
    /// still decides.
    #[test]
    async fn every_control_sends_the_acting_account_as_its_requester() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let user = AccountId::new();
        let admin = AccountId::new();
        let target = AccountId::new();
        for (name, auth, actor, authority) in [
            (
                "user",
                AuthCtx::agent_with_effective_surface(
                    user,
                    AccountEmail::new("user@golem"),
                    surface(every_agent_permission()),
                ),
                user,
                user,
            ),
            (
                "admin impersonation",
                impersonating(admin, target, every_agent_permission()),
                admin,
                target,
            ),
        ] {
            let decisions = send_every_control(&harness, auth).await;
            let requesters = take_control_requesters(&harness);
            let expected = account_caller(&harness, actor);

            assert_eq!(
                requesters
                    .iter()
                    .map(|(control, _)| *control)
                    .collect::<Vec<_>>(),
                CONTROLS,
                "{name}: a control did not reach the executor"
            );
            for (control, requester) in &requesters {
                assert_eq!(
                    requester, &expected,
                    "{name}: {control} sent another requester"
                );
            }
            let authority = account_caller(&harness, authority).immediate;
            for ((control, requester), decisions) in requesters.iter().zip(&decisions) {
                for decision in decisions {
                    assert_eq!(
                        &decision.caller, requester,
                        "{name}: {control} recorded a caller that its decision did not name"
                    );
                    assert!(
                        decision.principal.same_record(&authority),
                        "{name}: {control} was decided on the authority of {:?}",
                        decision.principal
                    );
                }
            }
        }
    }

    /// Under admin impersonation, the impersonated account's cards decide: without the
    /// permission the control is denied and nothing reaches the executor.
    #[test]
    async fn an_impersonated_control_is_decided_by_the_target_account() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let owned = harness.owned(&harness.keyed_agent_id());
        let without_simulate_crash = vec![
            agent_target(
                &harness.keyed_agent_id(),
                AgentVerb::View,
                AgentResourcePattern::Empty,
            ),
            every_agent_permission().remove(1),
        ];

        let denied = harness
            .worker_service
            .simulate_crash(
                &owned,
                None,
                impersonating(AccountId::new(), AccountId::new(), without_simulate_crash),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await;

        assert!(
            denied.is_err(),
            "the admin's impersonation was not decided by the target"
        );
        assert!(take_control_requesters(&harness).is_empty());
    }

    /// A request that names its caller, as an agent's resume, revert or cancel does, records that
    /// caller and is decided for it.
    #[test]
    async fn a_control_that_names_its_caller_records_that_caller() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let owned = harness.owned(&harness.keyed_agent_id());
        let named = Caller {
            original: account_caller(&harness, AccountId::new()).original,
            immediate: Principal::Anonymous,
            tokens: Vec::new(),
        };
        let service = &harness.worker_service;
        service.decisions.lock().unwrap().clear();

        service
            .resume(
                &owned,
                false,
                false,
                None,
                Some(named.clone()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        service
            .revert_worker_prepared(
                &owned,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: OplogIndex::from_u64(42),
                }),
                None,
                None,
                Some(named.clone()),
                AuthCtx::system(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .unwrap();
        service
            .cancel_invocation(
                &owned,
                &IdempotencyKey::new(Uuid::new_v4().to_string()),
                None,
                Some(named.clone()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        assert_eq!(
            take_control_requesters(&harness),
            vec![
                ("resume", named.clone()),
                ("revert", named.clone()),
                ("cancel-invocation", named.clone()),
            ]
        );
        let decisions = std::mem::take(&mut *service.decisions.lock().unwrap());
        assert!(!decisions.is_empty());
        for decision in decisions {
            assert_eq!(decision.caller, named, "a decision named another caller");
        }
    }

    /// An agent's resume, revert and cancel through the internal gRPC API must carry their
    /// caller: without one they are refused, and with one the service receives exactly it. A
    /// wake needs no caller: the service names the account of its auth context. A wake is still
    /// decided as a resume: without the Resume permission it is refused before the executor.
    #[test]
    async fn an_agents_control_records_the_caller_that_it_carries() {
        use crate::grpcapi::worker::WorkerGrpcApi;
        use golem_api_grpc::proto::golem::worker::v1::worker_service_server::WorkerService as _;
        use golem_api_grpc::proto::golem::worker::v1::{
            AgentError, CancelInvocationRequest, ResumeWorkerRequest, RevertWorkerRequest,
            agent_error, cancel_invocation_response, resume_worker_response,
            revert_worker_response,
        };

        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.keyed_agent_id();
        let environment_id = harness.environment_id;
        let system_caller = harness.worker_service.rest_caller(&AuthCtx::system());
        let may_resume = auth_ctx_with_permissions(vec![agent_target(
            &agent_id,
            AgentVerb::Resume,
            AgentResourcePattern::Empty,
        )]);
        let may_not_resume = auth_ctx_with_permissions(Vec::new());
        let resuming_account = harness.worker_service.rest_caller(&may_resume);
        let named = Caller {
            original: account_caller(&harness, AccountId::new()).original,
            immediate: Principal::Anonymous,
            tokens: Vec::new(),
        };
        let RestHarness {
            worker_service,
            worker_client,
            ..
        } = harness;
        let api = WorkerGrpcApi::new(Arc::new(worker_service));
        let take_control_requesters =
            || std::mem::take(&mut *worker_client.control_requesters.lock().unwrap());
        let refused = |error: Option<AgentError>| {
            matches!(
                error.and_then(|error| error.error),
                Some(agent_error::Error::BadRequest(body)) if body.errors == vec!["caller is missing".to_string()]
            )
        };
        let resume = |caller: Option<Caller>| ResumeWorkerRequest {
            agent_id: Some(agent_id.into()),
            force: Some(false),
            auth_ctx: Some(AuthCtx::system().into()),
            environment_id: Some(environment_id.into()),
            expected_fingerprint: None,
            wake: false,
            caller: caller.map(Into::into),
        };
        let revert = |caller: Option<Caller>| RevertWorkerRequest {
            agent_id: Some(agent_id.into()),
            target: Some(
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: OplogIndex::from_u64(42),
                })
                .into(),
            ),
            auth_ctx: Some(AuthCtx::system().into()),
            resolved_revert: None,
            environment_id: Some(environment_id.into()),
            caller: caller.map(Into::into),
        };
        let cancel = |caller: Option<Caller>| CancelInvocationRequest {
            agent_id: Some(agent_id.into()),
            idempotency_key: Some(Uuid::new_v4().into()),
            auth_ctx: Some(AuthCtx::system().into()),
            environment_id: Some(environment_id.into()),
            caller: caller.map(Into::into),
        };

        let resume_response = api
            .resume_worker(tonic::Request::new(resume(None)))
            .await
            .unwrap()
            .into_inner();
        assert!(refused(match resume_response.result {
            Some(resume_worker_response::Result::Error(error)) => Some(error),
            _ => None,
        }));
        let revert_response = api
            .revert_worker(tonic::Request::new(revert(None)))
            .await
            .unwrap()
            .into_inner();
        assert!(refused(match revert_response.result {
            Some(revert_worker_response::Result::Error(error)) => Some(error),
            _ => None,
        }));
        let cancel_response = api
            .cancel_invocation(tonic::Request::new(cancel(None)))
            .await
            .unwrap()
            .into_inner();
        assert!(refused(match cancel_response.result {
            Some(cancel_invocation_response::Result::Error(error)) => Some(error),
            _ => None,
        }));
        assert!(
            take_control_requesters().is_empty(),
            "a control without a caller reached the executor"
        );

        let wake_response = api
            .resume_worker(tonic::Request::new(ResumeWorkerRequest {
                wake: true,
                ..resume(None)
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            matches!(
                wake_response.result,
                Some(resume_worker_response::Result::Success(_))
            ),
            "a wake without a caller was refused: {:?}",
            wake_response.result
        );
        assert_eq!(take_control_requesters(), vec![("resume", system_caller)]);

        let wake_as = |auth: &AuthCtx| ResumeWorkerRequest {
            auth_ctx: Some(auth.clone().into()),
            wake: true,
            ..resume(None)
        };
        let denied_wake = api
            .resume_worker(tonic::Request::new(wake_as(&may_not_resume)))
            .await
            .unwrap()
            .into_inner();
        assert!(
            matches!(
                denied_wake.result,
                Some(resume_worker_response::Result::Error(_))
            ),
            "a wake without the Resume permission was accepted: {:?}",
            denied_wake.result
        );
        assert!(
            take_control_requesters().is_empty(),
            "a wake without the Resume permission reached the executor"
        );
        let allowed_wake = api
            .resume_worker(tonic::Request::new(wake_as(&may_resume)))
            .await
            .unwrap()
            .into_inner();
        assert!(
            matches!(
                allowed_wake.result,
                Some(resume_worker_response::Result::Success(_))
            ),
            "a wake with the Resume permission was refused: {:?}",
            allowed_wake.result
        );
        assert_eq!(
            take_control_requesters(),
            vec![("resume", resuming_account)]
        );

        api.resume_worker(tonic::Request::new(resume(Some(named.clone()))))
            .await
            .unwrap();
        api.revert_worker(tonic::Request::new(revert(Some(named.clone()))))
            .await
            .unwrap();
        api.cancel_invocation(tonic::Request::new(cancel(Some(named.clone()))))
            .await
            .unwrap();
        assert_eq!(
            take_control_requesters(),
            vec![
                ("resume", named.clone()),
                ("revert", named.clone()),
                ("cancel-invocation", named),
            ]
        );
    }

    #[test]
    async fn rest_create_records_the_account_caller() {
        let harness = RestHarness::new(AgentMode::Durable);
        let auth = AuthCtx::system();
        harness
            .worker_service
            .create_agent_rest(
                harness.environment_id,
                &harness.agent_type_name,
                harness.create_request(true),
                None,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let callers = harness
            .worker_client
            .created_callers
            .lock()
            .unwrap()
            .clone();
        assert_eq!(callers, vec![harness.worker_service.rest_caller(&auth)]);
        assert_eq!(
            callers[0].original.pair().unwrap().to_string(),
            format!(
                "(\"{}\",\"account:{}\")",
                test_golem_issuer(),
                auth.account_id().0.hyphenated()
            )
        );
    }

    #[test]
    async fn create_agent_rest_keyed_create_is_exclusive_at_the_keyed_id() {
        let harness = RestHarness::new(AgentMode::Durable);

        let response = harness
            .worker_service
            .create_agent_rest(
                harness.environment_id,
                &harness.agent_type_name,
                harness.create_request(true),
                None,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let expected = AgentId::keyed(harness.environment_id, test_type_id(), &harness.agent_key());
        assert_eq!(response.agent_id, expected);
        assert_eq!(
            response.agent_fingerprint,
            harness.worker_client.fingerprint
        );
        assert_eq!(harness.worker_client.created_agent_id(), expected);
        assert_eq!(
            *harness
                .worker_client
                .creating_ignore_already_existing
                .lock()
                .unwrap(),
            vec![false],
            "a keyed create must fail when the key is current"
        );
    }

    #[test]
    async fn create_agent_rest_rejects_an_ephemeral_type() {
        let harness = RestHarness::new(AgentMode::Ephemeral);

        for keyed in [true, false] {
            let error = harness
                .worker_service
                .create_agent_rest(
                    harness.environment_id,
                    &harness.agent_type_name,
                    harness.create_request(keyed),
                    None,
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .unwrap_err();

            assert!(
                matches!(error, WorkerServiceError::TypeChecker(_)),
                "keyed: {keyed}, error: {error:?}"
            );
        }
        assert!(harness.worker_client.created_targets().is_empty());
    }

    #[test]
    async fn create_agent_rest_without_a_key_derives_a_retry_stable_id_from_the_idempotency_key() {
        let harness = RestHarness::new(AgentMode::Durable);
        let auth = scoped_invocation_auth();
        let scope = harness
            .worker_service
            .rest_idempotency_scope(&auth)
            .unwrap();
        let key = IdempotencyKey::new("create-key".to_string());

        let mut created = Vec::new();
        for _ in 0..2 {
            created.push(
                harness
                    .worker_service
                    .create_agent_rest(
                        harness.environment_id,
                        &harness.agent_type_name,
                        harness.create_request(false),
                        Some(key.clone()),
                        auth.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap()
                    .agent_id,
            );
        }
        let expected =
            AgentId::idempotent_create(harness.environment_id, test_type_id(), &scope, &key);
        assert_eq!(created, vec![expected, expected]);
        assert_ne!(expected, harness.keyed_agent_id());

        let mut unkeyed = Vec::new();
        for _ in 0..2 {
            unkeyed.push(
                harness
                    .worker_service
                    .create_agent_rest(
                        harness.environment_id,
                        &harness.agent_type_name,
                        harness.create_request(false),
                        None,
                        auth.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap()
                    .agent_id,
            );
        }
        assert_ne!(unkeyed[0], unkeyed[1]);
        assert!(
            unkeyed
                .iter()
                .all(|agent_id| agent_id.type_id() == Some(test_type_id()))
        );
        assert!(
            harness
                .worker_client
                .created_targets()
                .iter()
                .all(RoutedTarget::creates)
        );
    }

    /// The scope of the idempotency key of a create is the pair of the original caller, which
    /// for a REST request is the pair of the account.
    #[test]
    async fn create_agent_rest_scopes_the_idempotency_key_by_the_original_caller() {
        use golem_common::model::auth::AccountRole;
        use golem_common::model::plan::PlanId;
        use golem_service_base::model::auth::UserAuthCtx;
        use std::collections::BTreeSet;

        let harness = RestHarness::new(AgentMode::Durable);
        let key = IdempotencyKey::new("create-key".to_string());
        let surface = || EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![PermissionTarget::Agent(ClassPermissionTarget {
                    owner: AgentOwnerPattern::AnyAgents,
                    verb: None,
                    resource: AgentResourcePattern::Any,
                })],
                negative: Vec::new(),
            }],
            upper: Vec::new(),
        };
        let email = || AccountEmail::new("caller@golem");
        let as_user = |account_id| {
            AuthCtx::User(UserAuthCtx {
                account_id,
                account_email: email(),
                account_plan_id: PlanId(uuid::Uuid::nil()),
                account_roles: BTreeSet::<AccountRole>::new(),
                effective_surface: surface(),
                delegation_surface: None,
                authenticated_by: None,
            })
        };
        let as_agent =
            |account_id| AuthCtx::agent_with_effective_surface(account_id, email(), surface());
        let as_admin = |admin, target| {
            AuthCtx::admin_impersonation(
                admin,
                target,
                email(),
                BTreeSet::new(),
                PlanId(uuid::Uuid::nil()),
                surface(),
            )
        };
        let create = |auth: AuthCtx| {
            let harness = &harness;
            let key = key.clone();
            async move {
                harness
                    .worker_service
                    .create_agent_rest(
                        harness.environment_id,
                        &harness.agent_type_name,
                        harness.create_request(false),
                        Some(key),
                        auth,
                        Surface::Rest,
                    )
                    .await
                    .unwrap()
                    .agent_id
            }
        };
        let account = AccountId::new();
        let admin = AccountId::new();

        let first = create(as_user(account)).await;
        let expected = AgentId::idempotent_create(
            harness.environment_id,
            test_type_id(),
            &IdempotencyScope::of(&harness.worker_service.rest_caller(&as_user(account)))
                .expect("an account has a pair"),
            &key,
        );
        assert_eq!(first, expected);
        // One original caller gets one agent, whatever kind of authority its request has.
        assert_eq!(first, create(as_user(account)).await);
        assert_eq!(first, create(as_agent(account)).await);
        // Two original callers never share a key.
        assert_ne!(first, create(as_user(AccountId::new())).await);
        // An admin that acts as the account does not get the agent of the account, and two
        // admins do not share an agent.
        let of_the_admin = create(as_admin(admin, account)).await;
        assert_ne!(first, of_the_admin);
        assert_eq!(of_the_admin, create(as_admin(admin, account)).await);
        assert_ne!(
            of_the_admin,
            create(as_admin(AccountId::new(), account)).await
        );
        // A system request has no caller scope: the key is ignored, and each create is new.
        let of_the_system = create(AuthCtx::system()).await;
        assert_ne!(of_the_system, create(AuthCtx::system()).await);
        assert_ne!(first, of_the_system);
    }

    #[test]
    async fn lookup_distinguishes_an_authorized_key_collision_from_absence() {
        let harness = RestHarness::new(AgentMode::Durable);
        let lookup = |auth| {
            harness.worker_service.lookup_agent_rest(
                harness.environment_id,
                &harness.agent_type_name,
                AgentKeyRequest {
                    parameters: empty_json_tuple(),
                },
                auth,
                Surface::Rest,
            )
        };
        assert!(matches!(
            lookup(AuthCtx::system()).await,
            Err(WorkerServiceError::AgentNotFound(_))
        ));
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        *harness.worker_client.metadata_canonical_key.lock().unwrap() =
            Some(harness.agent_key().to_string());
        let reference = lookup(AuthCtx::system()).await.unwrap();
        assert_eq!(reference.agent_id, harness.keyed_agent_id());
        assert_eq!(
            reference.agent_fingerprint,
            harness.worker_client.fingerprint
        );
        let denied = lookup(auth_ctx_with_permissions(vec![])).await.unwrap_err();

        *harness.worker_client.metadata_canonical_key.lock().unwrap() =
            Some("weather-agent(1)".into());
        assert!(matches!(lookup(AuthCtx::system()).await,
            Err(WorkerServiceError::GolemError(WorkerExecutorError::AgentKeyCollision { agent_id, .. }))
            if agent_id == harness.keyed_agent_id()));
        let denied_collision = lookup(auth_ctx_with_permissions(vec![])).await.unwrap_err();
        assert_eq!(
            denied_collision.to_string(),
            denied.to_string(),
            "denied callers must not learn about a collision"
        );
        assert!(
            harness.worker_client.created_targets().is_empty(),
            "lookup must not create"
        );
    }

    #[test]
    async fn create_agent_rest_derives_the_id_of_an_idempotent_create_from_the_caller_scope() {
        let harness = RestHarness::new(AgentMode::Durable);
        let key = IdempotencyKey::new("create-key".to_string());
        let create = |auth: AuthCtx| {
            let (harness, key) = (&harness, key.clone());
            async move {
                harness
                    .worker_service
                    .create_agent_rest(
                        harness.environment_id,
                        &harness.agent_type_name,
                        harness.create_request(false),
                        Some(key),
                        auth,
                        Surface::Rest,
                    )
                    .await
                    .unwrap()
                    .agent_id
            }
        };

        let first_caller = scoped_invocation_auth();
        let second_caller = scoped_invocation_auth();
        let scoped = [
            create(first_caller.clone()).await,
            create(first_caller).await,
            create(second_caller).await,
        ];
        let system = [
            create(AuthCtx::system()).await,
            create(AuthCtx::system()).await,
        ];

        assert_eq!(scoped[0], scoped[1], "one caller with one key");
        assert_ne!(scoped[0], scoped[2], "two callers with one key");
        assert_ne!(system[0], system[1], "a system caller has no caller scope");
        assert!(
            !scoped.contains(&system[0]) && !scoped.contains(&system[1]),
            "a system caller shares no ID with a scoped caller"
        );
    }

    #[test]
    async fn invoke_agent_rest_runs_an_ephemeral_invocation_on_an_instance_of_its_own() {
        let harness = RestHarness::new(AgentMode::Ephemeral);

        let response = harness
            .invoke_rest(harness.invoke_request(), None, AuthCtx::system())
            .await
            .unwrap();

        assert_eq!(
            response.component_revision,
            Some(harness.component_revision)
        );
        assert_eq!(response.agent_id, harness.worker_client.invoked_agent_id());
        assert_eq!(
            harness.worker_client.invocation_environment(),
            harness.environment_id
        );
        let invocations = harness.worker_client.invocations();
        assert_eq!(invocations.len(), 1);
        assert_eq!(response.idempotency_key.to_string(), invocations[0].1.value);
        assert_eq!(invocations[0].2, InvocationFreshnessDisposition::KnownFresh);
        assert_eq!(
            invocations[0].0,
            AgentId::ephemeral_invocation(
                harness.environment_id,
                test_type_id(),
                &invocations[0].1
            )
        );
        assert_ne!(invocations[0].0, harness.keyed_agent_id());
        assert!(harness.worker_client.invoked_targets()[0].creates());
    }

    #[test]
    async fn public_invocation_session_resolves_normalizes_and_builds_trusted_start() {
        let harness = RestHarness::new(AgentMode::Ephemeral);
        let idempotency_key = IdempotencyKey::new("public-session-key".to_string());

        let started = harness
            .worker_service
            .invoke_public_agent_session_v1(
                harness.public_invocation_start(idempotency_key.clone()),
                Box::pin(stream::empty()),
                AuthCtx::system(),
                |_, _| panic!("stream resolver called for a stream-free input"),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (routed_agent_id, start) = harness.worker_client.invocation_session_start();
        let trusted_agent_id: AgentId = start
            .target_agent_id()
            .cloned()
            .unwrap()
            .try_into()
            .unwrap();
        let trusted_idempotency_key: IdempotencyKey = start.idempotency_key.clone().unwrap().into();
        let request_key =
            InvocationRequestKey::try_from(start.request_key.clone().unwrap()).unwrap();
        assert!(matches!(request_key, InvocationRequestKey::Unkeyed(_)));

        assert_eq!(routed_agent_id, trusted_agent_id);
        assert_eq!(started.agent_id, trusted_agent_id);
        assert_eq!(started.component_id, Some(harness.component_id));
        assert_eq!(trusted_idempotency_key, idempotency_key);
        assert_eq!(
            trusted_agent_id,
            AgentId::ephemeral_invocation(
                harness.environment_id,
                test_type_id(),
                &request_key.owner_key("run")
            )
        );
        assert!(start.constructor.is_some());
        assert_eq!(
            start
                .component_id
                .map(|id| ComponentId::try_from(id).unwrap()),
            Some(harness.component_id)
        );
        assert_eq!(start.method_name.as_deref(), Some("run"));
        assert!(start.input.is_none());
        assert!(start.captured_method_input.is_some());
        assert!(start.allow_streams);
        assert!(start.auth_ctx.is_some());
        let expected_caller = harness.worker_service.rest_caller(&AuthCtx::system());
        let caller = Caller::try_from(start.caller.clone().unwrap()).unwrap();
        assert_eq!(caller, expected_caller);
        assert!(caller.original.equals(&caller.immediate));
        assert!(caller.tokens.is_empty());
        let Principal::Account(account) = &caller.original else {
            panic!("expected an account caller, got {:?}", caller.original);
        };
        assert_eq!(account.account_id, AuthCtx::system().account_id());
        assert_eq!(
            caller.original.pair().unwrap().to_string(),
            format!(
                "(\"{}\",\"account:{}\")",
                test_golem_issuer(),
                AuthCtx::system().account_id().0.hyphenated()
            )
        );
        assert_eq!(
            EnvironmentId::try_from(start.environment_id.unwrap()).unwrap(),
            harness.environment_id
        );
        assert!(start.component_owner_account_id.is_some());
        assert_eq!(
            start.mode(),
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await
        );
        assert!(start.schedule_at.is_none());
        assert_eq!(
            start.freshness_disposition(),
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
        );
        assert!(start.attempt_id.is_some());
        assert!(start.expected_callee_fingerprint.is_some());
    }

    #[test]
    async fn public_invocation_session_id_never_creates_and_pins_the_incarnation() {
        for case in [
            "missing",
            "wrong-type",
            "other-environment",
            "stale",
            "existing",
        ] {
            let harness = RestHarness::new_with_output(
                AgentMode::Durable,
                OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u32())))),
            );
            if case != "missing" {
                harness
                    .worker_client
                    .set_metadata_component_revision(harness.component_revision);
            }
            if case == "other-environment" {
                *harness
                    .worker_client
                    .metadata_environment_id
                    .lock()
                    .unwrap() = Some(EnvironmentId::new());
            }
            let mut start = harness.public_invocation_start(IdempotencyKey::fresh());
            let agent_id = if case == "wrong-type" {
                AgentId::keyed(
                    harness.environment_id,
                    TypeId::try_from(43u32).unwrap(),
                    &harness.agent_key(),
                )
            } else {
                harness.keyed_agent_id()
            };
            start.selector.target = PublicAgentTarget::Id {
                agent_id,
                expected_fingerprint: Some(if case == "stale" {
                    AgentFingerprint::new()
                } else {
                    harness.worker_client.fingerprint
                }),
            };
            let result = harness
                .worker_service
                .invoke_public_agent_session_v1(
                    start,
                    Box::pin(stream::empty()),
                    AuthCtx::system(),
                    |_, _| panic!("stream-free input"),
                    Surface::Rest,
                )
                .await;
            if case == "existing" {
                assert_eq!(result.unwrap().agent_id, agent_id);
                let (_, trusted) = harness.worker_client.invocation_session_start();
                assert!(trusted.constructor.is_none());
                assert_eq!(
                    trusted.expected_callee_fingerprint.map(Uuid::from),
                    Some(harness.worker_client.fingerprint.0)
                );
            } else {
                assert!(
                    matches!(
                        result,
                        Err(PublicAgentSessionStartError::Worker(
                            WorkerServiceError::AgentNotFound(_)
                        ))
                    ),
                    "{case}: {:?}",
                    result.err()
                );
                assert_eq!(
                    harness.worker_client.invocation_session_start_count(),
                    0,
                    "{case}"
                );
            }
            assert!(
                harness
                    .worker_client
                    .created_agent_ids
                    .lock()
                    .unwrap()
                    .is_empty(),
                "{case} must not create"
            );
        }
    }

    #[test]
    async fn public_invocation_session_rejects_create_only_overrides() {
        let harness = RestHarness::new(AgentMode::Durable);
        for target in [
            harness
                .public_invocation_start(IdempotencyKey::fresh())
                .selector
                .target,
            PublicAgentTarget::Id {
                agent_id: harness.keyed_agent_id(),
                expected_fingerprint: None,
            },
        ] {
            let mut start = harness.public_invocation_start(IdempotencyKey::fresh());
            start.selector.target = target;
            start.config.push(PublicConfigEntry {
                path: vec!["limit".to_string()],
                value: serde_json::json!({"kind": "u32", "value": 3}),
            });
            let result = harness
                .worker_service
                .invoke_public_agent_session_v1(
                    start,
                    Box::pin(stream::empty()),
                    AuthCtx::system(),
                    |_, _| panic!("rejected input"),
                    Surface::Rest,
                )
                .await;
            assert!(matches!(
                result,
                Err(PublicAgentSessionStartError::Worker(
                    WorkerServiceError::TypeChecker(_)
                ))
            ));
        }
        assert_eq!(harness.worker_client.invocation_session_start_count(), 0);
        assert!(
            harness
                .worker_client
                .created_agent_ids
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    async fn public_invocation_session_defers_output_schema_until_execution_is_ready() {
        let harness = RestHarness::new_with_pinned_and_latest_output(
            OutputSchema::Single(Box::new(SchemaType::string())),
            OutputSchema::Single(Box::new(SchemaType::u32())),
        );
        let mut start = harness.public_invocation_start(IdempotencyKey::fresh());
        start.selector.target = PublicAgentTarget::Id {
            agent_id: harness.keyed_agent_id(),
            expected_fingerprint: None,
        };
        let started = harness
            .worker_service
            .invoke_public_agent_session_v1(
                start,
                Box::pin(stream::empty()),
                AuthCtx::system(),
                |_, _| panic!("stream-free input"),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(started.component_revision, Some(ComponentRevision::INITIAL));
        assert_eq!(started.output_schema, None);
    }

    #[test]
    async fn public_invocation_session_rejects_a_selector_of_another_environment() {
        let harness = RestHarness::new(AgentMode::Durable);
        let mut start = harness.public_invocation_start(IdempotencyKey::fresh());
        start.environment_id = EnvironmentId::new();

        let result = harness
            .worker_service
            .invoke_public_agent_session_v1(
                start,
                Box::pin(stream::empty()),
                AuthCtx::system(),
                |_, _| panic!("stream resolver called for a rejected start"),
                Surface::Rest,
            )
            .await;

        assert!(matches!(
            result,
            Err(PublicAgentSessionStartError::Worker(
                WorkerServiceError::TypeChecker(_)
            ))
        ));
        assert_eq!(harness.worker_client.invocation_session_start_count(), 0);
    }

    #[test]
    async fn public_invocation_session_preserves_raw_live_stream_references() {
        let harness = RestHarness::new_with_input(
            AgentMode::Durable,
            InputSchema::Parameters(vec![NamedField::user_supplied(
                "input",
                SchemaType::stream(Some(SchemaType::u32())),
            )]),
        );
        let mut start = harness.public_invocation_start(IdempotencyKey::fresh());
        let provisional_ref = Uuid::new_v4();
        start.method_parameters = serde_json::json!({
            "kind": "record",
            "value": {"fields": [{
                "kind": "stream",
                "value": {"provisionalRef": provisional_ref}
            }]}
        })
        .try_into()
        .unwrap();
        let expected_input = golem_common::model::agent::AgentMethodInput::PublicJson(
            start.method_parameters.clone(),
        );

        let _responses = harness
            .worker_service
            .invoke_public_agent_session_v1(
                start,
                Box::pin(stream::empty()),
                AuthCtx::system(),
                |_, _| panic!("stream bindings must wait for the selected execution schema"),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (_, trusted_start) = harness.worker_client.invocation_session_start();
        assert!(trusted_start.input.is_none());
        let captured: golem_common::model::agent::AgentMethodInput =
            golem_common::serialization::deserialize(
                trusted_start.captured_method_input.as_ref().unwrap(),
            )
            .unwrap();
        assert_eq!(captured, expected_input);
        assert_eq!(
            trusted_start.expected_callee_fingerprint.map(Uuid::from),
            Some(harness.worker_client.fingerprint.0)
        );
        assert_eq!(
            harness.worker_client.created_agent_id(),
            harness.keyed_agent_id()
        );
        assert!(
            trusted_start.target_agent_id().is_none(),
            "a durable agent of a constructor is addressed by its key"
        );
    }

    #[test]
    async fn public_streaming_invocation_pins_the_resolved_callee_fingerprint() {
        let harness = RestHarness::new_with_output(
            AgentMode::Durable,
            OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u32())))),
        );

        harness
            .worker_service
            .invoke_public_agent_session_v1(
                harness.public_invocation_start(IdempotencyKey::fresh()),
                Box::pin(stream::empty()),
                AuthCtx::system(),
                |_, _| panic!("stream resolver called for a stream-free input"),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (_, trusted_start) = harness.worker_client.invocation_session_start();
        assert_eq!(
            trusted_start.expected_callee_fingerprint.map(Uuid::from),
            Some(harness.worker_client.fingerprint.0)
        );
    }

    // The executor's admission refuses KnownFresh together with an expected callee fingerprint,
    // so no start the worker service sends may combine the two.
    #[test]
    async fn public_ephemeral_streaming_start_is_not_known_fresh() {
        let harness = RestHarness::new_with_output(
            AgentMode::Ephemeral,
            OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u32())))),
        );

        harness
            .worker_service
            .invoke_public_agent_session_v1(
                harness.public_invocation_start(IdempotencyKey::fresh()),
                Box::pin(stream::empty()),
                AuthCtx::system(),
                |_, _| panic!("stream resolver called for a stream-free input"),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (_, trusted_start) = harness.worker_client.invocation_session_start();
        assert!(
            !(trusted_start.expected_callee_fingerprint.is_some()
                && trusted_start.freshness_disposition()
                    == golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh),
            "the start combines KnownFresh with an expected callee fingerprint, which the executor refuses"
        );
    }

    #[test]
    async fn session_start_with_expected_fingerprint_is_not_upgraded_to_known_fresh() {
        let harness = RestHarness::new(AgentMode::Ephemeral);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = AgentId::ephemeral_invocation(
            harness.environment_id,
            test_type_id(),
            &IdempotencyKey::fresh(),
        );
        let start = InvocationStart {
            target: Some(AgentTarget::Id(agent_id).try_into().unwrap()),
            environment_id: Some(harness.environment_id.into()),
            method_name: Some("run".to_string()),
            request_key: Some(InvocationRequestKey::Unkeyed(Uuid::new_v4()).into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(harness.worker_client.fingerprint.0.into()),
            ..Default::default()
        };

        let _responses = harness
            .worker_service
            .invoke_agent_session(
                start,
                Box::pin(stream::empty()),
                true,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (_, admitted) = harness.worker_client.invocation_session_start();
        assert!(admitted.expected_callee_fingerprint.is_some());
        assert_eq!(
            admitted.freshness_disposition(),
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist,
            "a start that expects an existing incarnation must reach the executor's guard, which refuses KnownFresh"
        );
    }

    #[test]
    async fn public_resume_reauthorizes_and_preserves_attachment_identity() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut resume = harness.public_resume();
        let requested = resume.clone();
        let auth = AuthCtx::system();
        let expected_auth = auth.clone().into();
        let expected_caller: golem_api_grpc::proto::golem::component::Caller =
            harness.worker_service.rest_caller(&auth).into();

        resume.auth_ctx = None;
        resume.caller = Some(Default::default());
        let stale_caller = resume.caller.clone();
        let _responses = harness
            .worker_service
            .resume_public_agent_session(resume, Box::pin(stream::empty()), auth, Surface::Rest)
            .await
            .unwrap();

        let (routed_agent_id, routed) = harness.worker_client.invocation_session_resume();
        assert_eq!(
            routed_agent_id,
            AgentId::try_from(requested.agent_id.unwrap()).unwrap()
        );
        assert_eq!(routed.idempotency_key, requested.idempotency_key);
        assert_eq!(routed.agent_id, requested.agent_id);
        assert_eq!(routed.environment_id, requested.environment_id);
        assert_eq!(routed.attachment_id, requested.attachment_id);
        assert_eq!(routed.attempt_id, requested.attempt_id);
        assert_eq!(
            routed.expected_callee_fingerprint,
            requested.expected_callee_fingerprint
        );
        assert_eq!(routed.expected_epoch, requested.expected_epoch);
        assert_eq!(routed.operation, requested.operation);
        assert_eq!(routed.cursors, requested.cursors);
        assert_eq!(routed.auth_ctx, Some(expected_auth));
        assert_eq!(routed.caller, Some(expected_caller));
        assert_ne!(routed.caller, stale_caller);
    }

    #[test]
    async fn public_takeover_preserves_the_requested_operation() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut takeover = harness.public_resume();
        takeover.operation = ResumeOperation::Takeover as i32;

        let _responses = harness
            .worker_service
            .resume_public_agent_session(
                takeover.clone(),
                Box::pin(stream::empty()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (_, routed) = harness.worker_client.invocation_session_resume();
        assert_eq!(routed.operation, ResumeOperation::Takeover as i32);
        assert_eq!(routed.expected_epoch, takeover.expected_epoch);
        assert_eq!(routed.attachment_id, takeover.attachment_id);
        assert_eq!(routed.attempt_id, takeover.attempt_id);
    }

    #[test]
    async fn trusted_resume_preserves_the_pinned_caller() {
        use golem_common::model::caller::{
            AgentPrincipal, Claims, Pair, TokenProvenance, UserPrincipal,
        };

        // A user's call that an agent made on the user's behalf, with a token: both roles and the
        // token must reach the executor as recorded, the claims byte for byte.
        let claims = r#"{"sub":"user-1", "nested":{"list":[1,2.50,{"deep":null}]},"n":1e3}"#;
        let pinned = Caller {
            original: Principal::User(UserPrincipal {
                pair: Pair::new("https://idp.example/", "user-1"),
                claims: Claims::from_json(claims.to_string()).unwrap(),
                authenticated_at: "2026-01-02T03:04:05.678Z".parse().unwrap(),
            }),
            immediate: Principal::Agent(AgentPrincipal::of_agent(
                "https://golem.example".to_string(),
                AgentId::from_parts(7, 0xc0),
                golem_common::model::AgentFingerprint(Uuid::from_u128(0xf1)),
                AgentTypeName("Relay".to_string()),
                EnvironmentId(Uuid::from_u128(0xe0)),
            )),
            tokens: vec![TokenProvenance {
                id: Uuid::from_u128(0x70c1),
                maker: Some(golem_common::model::caller::PrincipalRef::new(Pair::new(
                    "https://golem.example",
                    "account:1",
                ))),
            }],
        };
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut resume = harness.public_resume();
        let pinned_caller = Some(pinned.clone().into());
        resume.caller = pinned_caller.clone();

        let _responses = harness
            .worker_service
            .resume_agent_session(
                resume,
                Box::pin(stream::empty()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (_, routed) = harness.worker_client.invocation_session_resume();
        assert_eq!(routed.caller, pinned_caller);
        let routed = Caller::try_from(routed.caller.unwrap()).unwrap();
        assert_eq!(routed, pinned);
        match &routed.original {
            Principal::User(user) => assert_eq!(user.claims.as_json(), claims),
            other => panic!("the original caller is not the user: {other:?}"),
        }
    }

    #[test]
    async fn public_resume_of_an_agent_in_another_environment_is_not_found_before_dispatch() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut resume = harness.public_resume();
        resume.environment_id = Some(EnvironmentId::new().into());

        let error = match harness
            .worker_service
            .resume_public_agent_session(
                resume,
                Box::pin(stream::empty()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("resume reached an agent of another environment"),
        };

        assert!(matches!(error, WorkerServiceError::AgentNotFound(_)));
        assert_eq!(harness.worker_client.invocation_session_resume_count(), 0);
    }

    #[test]
    async fn unauthorized_public_resume_never_reaches_worker_dispatch() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let auth = AuthCtx::agent_with_effective_surface(
            AccountId(Uuid::new_v4()),
            AccountEmail::new("unauthorized-resume@golem"),
            EffectiveSurface {
                source_card_ids: vec![],
                lower: vec![],
                upper: vec![],
            },
        );

        let error = match harness
            .worker_service
            .resume_public_agent_session(
                harness.public_resume(),
                Box::pin(stream::empty()),
                auth,
                Surface::Rest,
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("an empty permission surface must reject resume"),
        };

        assert!(matches!(
            error,
            WorkerServiceError::AgentAccessDenied { .. }
        ));
        assert_eq!(harness.worker_client.invocation_session_resume_count(), 0);
    }

    #[test]
    fn public_invocation_values_reject_capabilities_and_constructor_streams_recursively() {
        use golem_schema::proto::golem::schema::{
            RecordValue, SchemaValue as ProtoSchemaValue, SchemaValueStreamReference, SecretValue,
            schema_value,
        };

        let nested = |value| ProtoSchemaValue {
            value: Some(schema_value::Value::RecordValue(RecordValue {
                fields: vec![ProtoSchemaValue { value: Some(value) }],
            })),
        };

        let secret = nested(schema_value::Value::SecretValue(SecretValue::default()));
        assert!(
            decode_public_schema_value(secret, true)
                .unwrap_err()
                .contains("host-managed capability")
        );

        let constructor_stream = nested(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id: 7 },
        ));
        assert!(
            decode_public_schema_value(constructor_stream, false)
                .unwrap_err()
                .contains("not valid in constructor parameters")
        );
    }

    #[test]
    async fn unauthorized_public_invocation_session_never_reaches_worker_dispatch() {
        let harness = RestHarness::new(AgentMode::Durable);
        let idempotency_key = IdempotencyKey::fresh();
        let auth = AuthCtx::agent_with_effective_surface(
            AccountId(Uuid::new_v4()),
            AccountEmail::new("unauthorized@golem"),
            EffectiveSurface {
                source_card_ids: vec![],
                lower: vec![],
                upper: vec![],
            },
        );

        let error = match harness
            .worker_service
            .invoke_public_agent_session_v1(
                harness.public_invocation_start(idempotency_key),
                Box::pin(stream::empty()),
                auth,
                |_, _| panic!("stream resolver called before authorization"),
                Surface::Rest,
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("an empty permission surface must reject the resolved agent selector"),
        };

        assert!(matches!(
            error,
            PublicAgentSessionStartError::Worker(WorkerServiceError::AuthError(_))
        ));
        assert_eq!(harness.worker_client.invocation_session_start_count(), 0);
    }

    #[test]
    async fn non_attached_modes_defer_streaming_classification_to_execution() {
        let harness = RestHarness::new_with_output(
            AgentMode::Durable,
            OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u8())))),
        );

        for (mode, schedule_at) in [
            (AgentInvocationMode::Await, None),
            (AgentInvocationMode::Schedule, None),
            (AgentInvocationMode::Schedule, Some(JiffTimestamp::now())),
        ] {
            let mut request = harness.invoke_request();
            request.mode = mode;
            request.schedule_at =
                schedule_at.map(golem_common::model::poem::datetime::OpenApiTimestamp);
            harness
                .invoke_rest(request, None, AuthCtx::system())
                .await
                .expect("the executor classifies the selected method");
        }
        assert_eq!(harness.worker_client.invocations().len(), 3);
    }

    #[test]
    async fn non_attached_stream_free_modes_still_dispatch() {
        let harness = RestHarness::new(AgentMode::Durable);

        for (mode, schedule_at) in [
            (AgentInvocationMode::Await, None),
            (AgentInvocationMode::Schedule, None),
            (AgentInvocationMode::Schedule, Some(JiffTimestamp::now())),
        ] {
            let mut request = harness.invoke_request();
            request.mode = mode;
            request.schedule_at =
                schedule_at.map(golem_common::model::poem::datetime::OpenApiTimestamp);
            harness
                .invoke_rest(request, None, AuthCtx::system())
                .await
                .expect("stream-free one-shot invocation must still dispatch");
        }

        assert_eq!(harness.worker_client.invocations().len(), 3);
    }

    #[test]
    async fn invoke_agent_forwards_the_expected_fingerprint_without_known_fresh() {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let harness = RestHarness::new(mode);
            harness
                .worker_client
                .set_metadata_component_revision(harness.component_revision);
            let agent_id = match mode {
                AgentMode::Durable => harness.keyed_agent_id(),
                AgentMode::Ephemeral => AgentId::ephemeral_invocation(
                    harness.environment_id,
                    test_type_id(),
                    &IdempotencyKey::fresh(),
                ),
            };
            let expected = harness.worker_client.fingerprint;
            for fingerprint in [Some(expected), None] {
                harness
                    .worker_service
                    .invoke_agent(
                        harness.environment_id,
                        AgentTarget::Id(agent_id),
                        None,
                        None,
                        Some("run".to_string()),
                        Some(SchemaValue::Record { fields: vec![] }.try_into().unwrap()),
                        golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                        None,
                        InvocationRequestKey::external(None, None),
                        None,
                        true,
                        InvocationFreshnessDisposition::KnownFresh,
                        Vec::new(),
                        AuthCtx::system(),
                        Caller::anonymous().into(),
                        None,
                        None,
                        fingerprint,
                        false,
                        Surface::Rest,
                    )
                    .await
                    .unwrap();
            }
            assert_eq!(
                harness.worker_client.invocation_expected_fingerprints(),
                vec![Some(expected), None],
                "{mode:?}"
            );
            assert!(
                harness
                    .worker_client
                    .invocations()
                    .iter()
                    .all(|invocation| invocation.0 == agent_id),
                "{mode:?}"
            );
            // A trusted caller may declare the agent fresh, but a caller that expects an
            // existing incarnation must reach the executor's existing-only guard.
            let freshness: Vec<_> = harness
                .worker_client
                .invocations()
                .into_iter()
                .map(|invocation| invocation.2)
                .collect();
            assert_eq!(
                freshness,
                vec![
                    InvocationFreshnessDisposition::MayExist,
                    InvocationFreshnessDisposition::KnownFresh
                ],
                "{mode:?}"
            );
        }
    }

    // A caller that names an incarnation is answered for that incarnation before its input is
    // validated, so a method that only the incarnation's own revision may have is not reported
    // as invalid input when the incarnation is gone or was replaced.
    #[test]
    async fn invoke_agent_with_expected_fingerprint_checks_the_incarnation_before_the_method() {
        let harness = RestHarness::new(AgentMode::Durable);
        let agent_id = harness.keyed_agent_id();
        let invoke = |fingerprint| {
            harness.worker_service.invoke_agent(
                harness.environment_id,
                AgentTarget::Id(agent_id),
                None,
                None,
                Some("no-such-method".to_string()),
                Some(SchemaValue::Record { fields: vec![] }.try_into().unwrap()),
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                None,
                InvocationRequestKey::external(None, None),
                None,
                true,
                InvocationFreshnessDisposition::MayExist,
                Vec::new(),
                AuthCtx::system(),
                Caller::anonymous().into(),
                None,
                None,
                fingerprint,
                false,
                Surface::Rest,
            )
        };

        let missing = invoke(Some(harness.worker_client.fingerprint)).await;
        assert!(
            matches!(missing, Err(WorkerServiceError::AgentNotFound(_))),
            "{missing:?}"
        );

        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let replaced = invoke(Some(AgentFingerprint::new())).await;
        assert!(
            matches!(replaced, Err(WorkerServiceError::AgentNotFound(_))),
            "{replaced:?}"
        );

        let unpinned = invoke(None).await;
        assert!(unpinned.is_ok(), "{unpinned:?}");
        assert_eq!(harness.worker_client.invocations().len(), 1);
    }

    // A session start that names an incarnation is answered for that incarnation before its
    // method is looked up, so a method missing from the deployed component is not reported as a
    // validation failure when the incarnation is gone or was replaced.
    #[test]
    async fn session_start_with_expected_fingerprint_checks_the_incarnation_before_the_method() {
        let harness = RestHarness::new(AgentMode::Durable);
        let start = |fingerprint: AgentFingerprint| InvocationStart {
            target: Some(
                AgentTarget::Id(harness.keyed_agent_id())
                    .try_into()
                    .unwrap(),
            ),
            environment_id: Some(harness.environment_id.into()),
            method_name: Some("no-such-method".to_string()),
            request_key: Some(InvocationRequestKey::external(None, None).into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(fingerprint.0.into()),
            ..Default::default()
        };

        let missing = harness
            .worker_service
            .invoke_agent_session(
                start(harness.worker_client.fingerprint),
                Box::pin(stream::empty()),
                true,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await;
        assert!(
            matches!(missing, Err(WorkerServiceError::AgentNotFound(_))),
            "{:?}",
            missing.err()
        );

        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let replaced = harness
            .worker_service
            .invoke_agent_session(
                start(AgentFingerprint::new()),
                Box::pin(stream::empty()),
                true,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await;
        assert!(
            matches!(replaced, Err(WorkerServiceError::AgentNotFound(_))),
            "{:?}",
            replaced.err()
        );
        assert_eq!(harness.worker_client.invocation_session_start_count(), 0);
    }

    #[test]
    async fn one_shot_native_and_protobuf_inputs_reach_execution_without_schema_validation() {
        let harness = RestHarness::new_with_input(
            AgentMode::Durable,
            InputSchema::Parameters(vec![NamedField::user_supplied(
                "bytes",
                SchemaType::list(SchemaType::u8()),
            )]),
        );
        for mode in [AgentInvocationMode::Await, AgentInvocationMode::Schedule] {
            let mut request = harness.invoke_request();
            request.mode = mode;
            request.method_parameters =
                golem_common::schema::ExternalSchemaValue::try_from(SchemaValue::Record {
                    fields: vec![SchemaValue::List {
                        elements: vec![SchemaValue::U8(3), SchemaValue::String("bad".into())],
                    }],
                })
                .unwrap();
            harness
                .invoke_rest(request, None, AuthCtx::system())
                .await
                .expect("input validation belongs to the selected execution");
        }
        for input in [
            SchemaValue::Record {
                fields: vec![SchemaValue::List {
                    elements: (0..10_000)
                        .map(|i| SchemaValue::U8((i % 251) as u8))
                        .collect(),
                }],
            },
            SchemaValue::Record {
                fields: vec![SchemaValue::List {
                    elements: vec![SchemaValue::U8(3), SchemaValue::String("bad".into())],
                }],
            },
        ] {
            let captured: golem_common::model::agent::AgentMethodInput =
                input.clone().try_into().unwrap();
            let result = harness
                .worker_service
                .invoke_agent(
                    harness.environment_id,
                    AgentTarget::Key(harness.agent_key()),
                    None,
                    Some(harness.component_id),
                    Some("run".to_string()),
                    Some(input.try_into().unwrap()),
                    golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32,
                    None,
                    InvocationRequestKey::external(None, None),
                    None,
                    false,
                    InvocationFreshnessDisposition::MayExist,
                    Vec::new(),
                    AuthCtx::system(),
                    Caller::anonymous().into(),
                    None,
                    None,
                    None,
                    false,
                    Surface::Rest,
                )
                .await;
            assert!(result.is_ok(), "unexpected result: {result:?}");
            assert_eq!(
                harness
                    .worker_client
                    .invocation_inputs
                    .lock()
                    .unwrap()
                    .last(),
                Some(&Some(captured))
            );
        }
        assert_eq!(harness.worker_client.invocations().len(), 4);
    }

    #[test]
    async fn new_invocations_resolve_the_deployed_type_and_existing_inputs_reach_execution() {
        use crate::config::ComponentServiceConfig;
        use crate::custom_api::call_agent::CallAgentHandler;
        use crate::custom_api::route_resolver::ResolvedRouteEntry;
        use crate::custom_api::{
            ResponseBody, RichCompiledRoute, RichRequest, RichRouteBehaviour, RichRouteSecurity,
        };
        use crate::service::component::RemoteComponentService;
        use crate::service::component::tests::TestRegistry;
        use golem_common::model::domain_registration::Domain;
        use golem_schema::http::HttpRequestTarget;
        use golem_service_base::custom_api::{
            AgentRouteMode, AgentSelection, CallAgentBehaviour, CompiledInputSchema,
            CompiledOutputSchema, MethodParameter, PathSegmentType, QueryOrHeaderType,
            RequestBodySchema,
        };

        for new_type in [true, false] {
            let harness = RestHarness::new(AgentMode::Durable);
            let a = harness
                .worker_service
                .component_service
                .get_current_by_id(harness.component_id)
                .await
                .unwrap();
            let type_name = if new_type {
                AgentTypeName("Greeter".into())
            } else {
                harness.agent_type_name.clone()
            };
            let mut agent_type = test_agent_type(type_name.clone(), AgentMode::Durable);
            agent_type.methods[0].input_schema =
                InputSchema::Parameters(vec![NamedField::user_supplied(
                    "message",
                    SchemaType::string(),
                )]);
            agent_type.methods[0].output_schema =
                OutputSchema::Single(Box::new(SchemaType::string()));
            let method_input = agent_type.methods[0].input_schema.clone();
            let b = test_component(
                a.id,
                a.environment_id,
                a.account_id,
                ComponentRevision::new(1).unwrap(),
                agent_type.clone(),
            );
            let registry = Arc::new(TestRegistry::new(
                vec![a.clone(), b.clone()],
                Some(a.clone()),
            ));
            let components = Arc::new(RemoteComponentService::new(
                registry.clone(),
                &ComponentServiceConfig::default(),
            ));
            components.get_current_by_id(a.id).await.unwrap();
            let agent_types = agent_type_resolver(Arc::new(TestRegistryService {
                removed: false,
                older: Vec::new(),
                provisional_tool_state: None,
                resolved: ResolvedAgentType {
                    registered_agent_type: RegisteredAgentType {
                        type_id: test_type_id(),
                        agent_type,
                        implemented_by: RegisteredAgentTypeImplementer {
                            component_id: b.id,
                            component_revision: b.revision,
                            component_name: b.component_name.0.clone(),
                            account_id: b.account_id,
                            account_email: b.account_email.clone(),
                        },
                    },
                    environment_id: b.environment_id,
                    deployment_revision: DeploymentRevision::new(1).unwrap(),
                    current_deployment_revision: None,
                },
            }));
            let agent_id = AgentId::keyed(
                a.environment_id,
                test_type_id(),
                &AgentKey::new(type_name.clone(), empty_constructor_parameters()).unwrap(),
            );
            let input = SchemaValue::Record {
                fields: vec![SchemaValue::String("new schema".into())],
            };
            let behaviour = CallAgentBehaviour {
                route_mode: AgentRouteMode::Plain,
                base_path_variables: 0,
                durable_streams: None,
                component_id: a.id,
                component_revision: b.revision,
                agent_type: type_name.clone(),
                agent_mode: AgentMode::Durable,
                constructor_input: CompiledInputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    input_schema: InputSchema::Parameters(vec![]),
                },
                constructor_parameters: vec![],
                agent_selection: AgentSelection::Key,
                method_name: "run".into(),
                method_input: CompiledInputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![
                        golem_common::schema::NamedFieldType {
                            name: "message".into(),
                            body: SchemaType::string(),
                            metadata: Default::default(),
                        },
                    ])),
                    input_schema: method_input,
                },
                body: RequestBodySchema::Unused,
                method_parameters: vec![MethodParameter::Query {
                    query_parameter_name: "message".into(),
                    parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::Str),
                }],
                expected_agent_response: CompiledOutputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::string()),
                    output_schema: OutputSchema::Single(Box::new(SchemaType::string())),
                },
                method_description: None,
                read_only: None,
            };
            let resolved = ResolvedRouteEntry {
                domain: Domain("example.com".into()),
                public_scheme: "http".into(),
                public_authority: "example.com".into(),
                route: Arc::new(RichCompiledRoute {
                    account_id: a.account_id,
                    account_email: a.account_email.clone(),
                    environment_id: a.environment_id,
                    deployment_revision: DeploymentRevision::new(1).unwrap(),
                    route_id: 1,
                    route_match: golem_common::model::agent::HttpMethod::Method(
                        golem_schema::http::HttpMethod::Get(Default::default()),
                    )
                    .into(),
                    path: vec![],
                    behavior: RichRouteBehaviour::CallAgent(behaviour.clone()),
                    security: RichRouteSecurity::None,
                    cors: golem_service_base::custom_api::CorsOptions {
                        allowed_patterns: vec![],
                    },
                }),
                captured_path_parameters: vec![],
                request_target: HttpRequestTarget::parse("/").unwrap(),
                openapi_inputs: None,
            };
            let mut output = harness
                .worker_client
                .invocation_output
                .lock()
                .unwrap()
                .clone();
            output.result = golem_common::model::AgentInvocationResult::AgentMethod {
                output: SchemaValue::String("hello from deployed agent".into()),
            };
            harness.worker_client.set_invocation_output(output);
            let worker_service = Arc::new(WorkerService::new(
                components.clone(),
                harness.worker_service._auth_service.clone(),
                harness.worker_service.limit_service.clone(),
                harness.worker_client.clone(),
                harness.worker_service.agent_resolution_cache.clone(),
                agent_types,
                test_golem_issuer(),
                crate::service::worker::test_audit::test_audit(),
            ));
            let handler = CallAgentHandler::new(worker_service.clone());
            let mut request = RichRequest::new(
                poem::Request::builder()
                    .uri("/?message=new%20schema".parse().unwrap())
                    .header("host", "example.com")
                    .finish(),
            );
            let response = handler
                .handle_call_agent_behaviour(&mut request, &resolved, &behaviour)
                .await
                .expect("a new HTTP invocation must use the deployed revision of its agent type");
            assert_eq!(response.status, http::StatusCode::OK);
            let ResponseBody::ComponentModelJsonBody { body } = response.body else {
                panic!("expected JSON HTTP response")
            };
            assert_eq!(
                body.value(),
                &SchemaValue::String("hello from deployed agent".into())
            );
            assert_eq!(harness.worker_client.invoked_agent_id(), agent_id);
            if new_type {
                continue;
            }
            *harness
                .worker_client
                .metadata_component_revision
                .lock()
                .unwrap() = Some(a.revision);
            let invoke = |input: SchemaValue| {
                worker_service.invoke_agent(
                    a.environment_id,
                    AgentTarget::Id(agent_id),
                    None,
                    None,
                    Some("run".into()),
                    Some(input.try_into().unwrap()),
                    golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                    None,
                    InvocationRequestKey::external(None, None),
                    None,
                    false,
                    InvocationFreshnessDisposition::MayExist,
                    vec![],
                    AuthCtx::system(),
                    Caller::anonymous().into(),
                    None,
                    None,
                    None,
                    false,
                    Surface::Rest,
                )
            };
            invoke(input)
                .await
                .expect("the executor selects the existing agent's input schema");
            invoke(SchemaValue::Record { fields: vec![] })
                .await
                .expect("existing agent must still accept its recorded revision's input");
        }
    }

    #[test]
    async fn rest_output_capability_restrictions_reach_selected_execution() {
        for capability in [
            SchemaType::secret(Default::default()),
            SchemaType::quota_token(Default::default()),
            SchemaType::permission_card(Default::default()),
        ] {
            for output in [capability.clone(), SchemaType::option(capability)] {
                let harness = RestHarness::new_with_output(
                    AgentMode::Durable,
                    OutputSchema::Single(Box::new(output)),
                );
                for (mode, schedule_at) in [
                    (AgentInvocationMode::Await, None),
                    (AgentInvocationMode::Schedule, None),
                    (AgentInvocationMode::Schedule, Some(JiffTimestamp::now())),
                ] {
                    let mut request = harness.invoke_request();
                    request.mode = mode;
                    request.schedule_at =
                        schedule_at.map(golem_common::model::poem::datetime::OpenApiTimestamp);
                    harness
                        .invoke_rest(request, None, AuthCtx::system())
                        .await
                        .expect("the selected execution checks output capabilities");
                }
                let inputs = harness.worker_client.invocation_inputs.lock().unwrap();
                assert_eq!(inputs.len(), 3);
                assert!(inputs.iter().all(|input| matches!(input,
                    Some(golem_common::model::agent::AgentMethodInput::Native(input)) if input.is_external_rest()
                )));
            }
        }
    }

    #[test]
    async fn rest_output_capability_classification_does_not_use_metadata_revision() {
        let capability_output =
            OutputSchema::Single(Box::new(SchemaType::secret(Default::default())));
        let pinned_capability = RestHarness::new_with_pinned_and_latest_output(
            capability_output.clone(),
            OutputSchema::Unit,
        );
        pinned_capability
            .invoke_rest(pinned_capability.invoke_request(), None, AuthCtx::system())
            .await
            .expect("the executor selects the output schema");
        assert_eq!(pinned_capability.worker_client.invocations().len(), 1);

        let pinned_plain =
            RestHarness::new_with_pinned_and_latest_output(OutputSchema::Unit, capability_output);
        pinned_plain
            .invoke_rest(pinned_plain.invoke_request(), None, AuthCtx::system())
            .await
            .expect("the pinned ordinary output must remain dispatchable");
        assert_eq!(pinned_plain.worker_client.invocations().len(), 1);
    }

    #[test]
    async fn non_attached_classification_does_not_use_metadata_revision() {
        let stream_output =
            OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u8()))));
        let pinned_streaming = RestHarness::new_with_pinned_and_latest_output(
            stream_output.clone(),
            OutputSchema::Unit,
        );

        pinned_streaming
            .invoke_rest(pinned_streaming.invoke_request(), None, AuthCtx::system())
            .await
            .expect("the executor selects the streaming policy");
        assert_eq!(pinned_streaming.worker_client.invocations().len(), 1);

        let pinned_stream_free =
            RestHarness::new_with_pinned_and_latest_output(OutputSchema::Unit, stream_output);
        pinned_stream_free
            .invoke_rest(pinned_stream_free.invoke_request(), None, AuthCtx::system())
            .await
            .expect("the pinned stream-free revision must remain dispatchable");
        assert_eq!(pinned_stream_free.worker_client.invocations().len(), 1);
    }

    #[test]
    async fn ephemeral_rest_invocations_get_fresh_identities_per_request() {
        let harness = RestHarness::new(AgentMode::Ephemeral);

        let first = harness
            .invoke_rest(harness.invoke_request(), None, AuthCtx::system())
            .await
            .unwrap();
        let second = harness
            .invoke_rest(harness.invoke_request(), None, AuthCtx::system())
            .await
            .unwrap();

        let invocations = harness.worker_client.invocations();
        assert_eq!(invocations.len(), 2);
        assert_ne!(invocations[0].1, invocations[1].1);
        assert_ne!(invocations[0].0, invocations[1].0);
        assert_eq!(first.agent_id, invocations[0].0);
        assert_eq!(first.idempotency_key.to_string(), invocations[0].1.value);
        assert_eq!(second.agent_id, invocations[1].0);
        assert_eq!(second.idempotency_key.to_string(), invocations[1].1.value);
        for (agent_id, owner_key, _) in &invocations {
            assert_eq!(
                *agent_id,
                AgentId::ephemeral_invocation(harness.environment_id, test_type_id(), owner_key)
            );
        }
        assert!(
            invocations
                .iter()
                .all(|invocation| invocation.2 == InvocationFreshnessDisposition::KnownFresh)
        );
    }

    #[test]
    async fn caller_supplied_key_derives_stable_ephemeral_identity_conservatively() {
        let harness = RestHarness::new(AgentMode::Ephemeral);
        let idempotency_key = IdempotencyKey::new("caller-selected-key".to_string());
        let auth = scoped_invocation_auth();
        let seed = InvocationRequestKey::external(
            harness.worker_service.rest_idempotency_scope(&auth),
            Some(&idempotency_key),
        )
        .owner_key("run");
        let request = harness.invoke_request();

        harness
            .invoke_rest(request.clone(), Some(idempotency_key.clone()), auth.clone())
            .await
            .unwrap();
        harness
            .invoke_rest(request, Some(idempotency_key), auth)
            .await
            .unwrap();

        let invocations = harness.worker_client.invocations();
        assert_eq!(invocations.len(), 2);
        assert_eq!(invocations[0].0, invocations[1].0);
        assert_eq!(
            invocations[0].0,
            AgentId::ephemeral_invocation(harness.environment_id, test_type_id(), &seed)
        );
        assert_eq!(invocations[0].1, seed);
        assert_eq!(invocations[1].1, seed);
        assert!(
            invocations
                .iter()
                .all(|invocation| invocation.2 == InvocationFreshnessDisposition::MayExist)
        );
    }

    #[test]
    async fn scheduled_ephemeral_invocation_preserves_supplied_identity_key_and_time() {
        let harness = RestHarness::new(AgentMode::Ephemeral);
        let idempotency_key = IdempotencyKey::new("scheduled-tool-call".to_string());
        let auth = scoped_invocation_auth();
        let seed = InvocationRequestKey::external(
            harness.worker_service.rest_idempotency_scope(&auth),
            Some(&idempotency_key),
        )
        .owner_key("run");
        let schedule_at = JiffTimestamp::now();
        let expected_schedule_at = ::prost_types::Timestamp {
            seconds: schedule_at.as_second(),
            nanos: schedule_at.subsec_nanosecond(),
        };
        let mut request = harness.invoke_request();
        request.mode = AgentInvocationMode::Schedule;
        request.schedule_at = Some(golem_common::model::poem::datetime::OpenApiTimestamp(
            schedule_at,
        ));

        let response = harness
            .invoke_rest(request, Some(idempotency_key), auth)
            .await
            .unwrap();

        let invocations = harness.worker_client.invocations();
        assert_eq!(invocations.len(), 1);
        assert_eq!(response.agent_id, invocations[0].0);
        assert_eq!(response.idempotency_key.to_string(), seed.value);
        assert_eq!(invocations[0].1, seed);
        assert_eq!(
            invocations[0].0,
            AgentId::ephemeral_invocation(harness.environment_id, test_type_id(), &seed)
        );
        assert_eq!(invocations[0].2, InvocationFreshnessDisposition::MayExist);
        assert_eq!(
            harness.worker_client.invocation_modes_and_schedules(),
            vec![(
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32,
                Some(expected_schedule_at),
            )]
        );
    }

    #[test]
    async fn fresh_durable_binding_uses_distinct_targets_without_ephemeral_freshness() {
        let harness = RestHarness::new(AgentMode::Durable);
        let request_key = InvocationRequestKey::external(None, None);
        let mut targets = HashSet::new();
        for _ in 0..2 {
            let (target, _, freshness) = harness
                .worker_service
                .bound_invocation_target(
                    harness.component_id,
                    &harness.agent_type_name,
                    Some(&harness.constructor()),
                    AgentBinding::Fresh,
                    &request_key,
                    "run",
                    &AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .unwrap();
            assert!(target.creates());
            assert_eq!(freshness, InvocationFreshnessDisposition::MayExist);
            assert!(targets.insert(target.agent_id));
        }
    }

    #[test]
    async fn ephemeral_session_entry_is_stable_and_lookup_is_observation_only() {
        let harness = RestHarness::new(AgentMode::Ephemeral);
        let idempotency_key = IdempotencyKey::new("session-tool-call".to_string());
        let request_key = InvocationRequestKey::external(
            harness
                .worker_service
                .rest_idempotency_scope(&scoped_invocation_auth()),
            Some(&idempotency_key),
        );
        let seed = request_key.owner_key("run");
        let expected_agent_id =
            AgentId::ephemeral_invocation(harness.environment_id, test_type_id(), &seed);

        let mut targets = Vec::new();
        for _ in 0..2 {
            let (target, _, freshness_disposition) = harness
                .worker_service
                .bound_invocation_target(
                    harness.component_id,
                    &harness.agent_type_name,
                    Some(&harness.constructor()),
                    AgentBinding::Constructor,
                    &request_key,
                    "run",
                    &AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .unwrap();
            assert_eq!(
                freshness_disposition,
                InvocationFreshnessDisposition::MayExist
            );
            assert!(target.creates());
            targets.push(target);
        }
        assert_eq!(targets[0].agent_id, expected_agent_id);
        assert_eq!(targets[1].agent_id, expected_agent_id);

        let mut start = InvocationStart {
            method_name: Some("run".to_string()),
            request_key: Some(request_key.into()),
            idempotency_key: Some(idempotency_key.clone().into()),
            caller: Some(Default::default()),
            environment_id: Some(harness.environment_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(Uuid::new_v4().into()),
            ..Default::default()
        };
        targets[0].apply(&mut start);

        let _responses = harness
            .worker_service
            .invoke_agent_session(
                start.clone(),
                Box::pin(stream::empty()),
                true,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let starts = harness.worker_client.invocation_session_starts();
        let (routed_agent_id, admitted_start) = &starts[0];
        let admitted_agent_id: AgentId = admitted_start
            .target_agent_id()
            .cloned()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(routed_agent_id, &admitted_agent_id);
        assert_eq!(admitted_agent_id, expected_agent_id);
        assert_eq!(
            admitted_start.mode,
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32
        );
        assert_eq!(
            admitted_start.idempotency_key.clone().map(Into::into),
            Some(idempotency_key.clone())
        );
        assert_eq!(
            admitted_start.freshness_disposition(),
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
        );

        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        RoutedTarget::existing(admitted_agent_id, Some(harness.agent_type_name.clone()))
            .apply(&mut start);
        let final_key = IdempotencyKey::from_uuid(
            InvocationRequestKey::try_from(start.request_key.clone().unwrap())
                .unwrap()
                .finalize(admitted_agent_id, harness.worker_client.fingerprint, "run")
                .id()
                .0,
        );
        start.idempotency_key = Some(final_key.clone().into());
        start.mode = golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32;
        start.freshness_disposition =
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32;
        let _responses = harness
            .worker_service
            .invoke_agent_session(
                start,
                Box::pin(stream::empty()),
                false,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let starts = harness.worker_client.invocation_session_starts();
        assert_eq!(starts.len(), 2);
        let (lookup_routed_agent_id, lookup_start) = &starts[1];
        assert_eq!(lookup_routed_agent_id, &admitted_agent_id);
        assert_eq!(
            lookup_start.target_agent_id(),
            Some(&admitted_agent_id.into())
        );
        assert!(lookup_start.constructor.is_none());
        assert!(lookup_start.component_id.is_none());
        assert_eq!(
            lookup_start.mode,
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32
        );
        assert_eq!(
            lookup_start.idempotency_key.clone().map(Into::into),
            Some(final_key)
        );
        assert_eq!(
            lookup_start.freshness_disposition(),
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
        );
    }

    #[test]
    async fn rest_invocation_requires_exactly_one_of_agent_id_and_parameters() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut both = harness.invoke_request();
        both.agent_id = Some(harness.keyed_agent_id());
        let mut neither = harness.invoke_request();
        neither.parameters = None;

        for request in [both, neither] {
            let result = harness.invoke_rest(request, None, AuthCtx::system()).await;
            assert!(
                matches!(result, Err(WorkerServiceError::TypeChecker(_))),
                "{result:?}"
            );
        }
        assert!(harness.worker_client.invocations().is_empty());
    }

    #[test]
    async fn rest_invocation_by_agent_id_never_creates_the_agent() {
        let harness = RestHarness::new(AgentMode::Durable);
        let by_id = |agent_id: AgentId| {
            let mut request = harness.invoke_request();
            request.agent_id = Some(agent_id);
            request.parameters = None;
            request
        };

        let missing = harness
            .invoke_rest(by_id(harness.keyed_agent_id()), None, AuthCtx::system())
            .await;
        assert!(
            matches!(missing, Err(WorkerServiceError::AgentNotFound(_))),
            "{missing:?}"
        );

        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let other_type = AgentId::from_parts(test_type_id().get() + 1, 1);
        let mistyped = harness
            .invoke_rest(by_id(other_type), None, AuthCtx::system())
            .await;
        assert!(
            matches!(mistyped, Err(WorkerServiceError::AgentNotFound(_))),
            "{mistyped:?}"
        );
        assert!(harness.worker_client.invocations().is_empty());

        let response = harness
            .invoke_rest(by_id(harness.keyed_agent_id()), None, AuthCtx::system())
            .await
            .unwrap();
        assert_eq!(response.agent_id, harness.keyed_agent_id());
        let targets = harness.worker_client.invoked_targets();
        assert_eq!(targets.len(), 1);
        assert!(
            !targets[0].creates(),
            "an ID-bound invocation must not create"
        );
        assert!(harness.worker_client.created_targets().is_empty());
    }

    #[test]
    async fn prepared_session_owners_are_scoped_by_caller_and_operation_and_survive_retry() {
        let harness = RestHarness::new(AgentMode::Ephemeral);
        let raw = IdempotencyKey::from("shared-raw-key");
        let scope = |subject: &str| IdempotencyScope::Pair {
            issuer: "https://issuer.example".to_string(),
            subject: subject.to_string(),
        };
        let requests = [
            (
                InvocationRequestKey::External {
                    scope: scope("caller"),
                    key: raw.clone(),
                },
                "run",
            ),
            (
                InvocationRequestKey::External {
                    scope: scope("another-caller"),
                    key: raw.clone(),
                },
                "run",
            ),
            (
                InvocationRequestKey::External {
                    scope: scope("caller"),
                    key: raw.clone(),
                },
                "other",
            ),
            (InvocationRequestKey::external(None, Some(&raw)), "run"),
            (InvocationRequestKey::external(None, Some(&raw)), "run"),
        ];
        let mut owners = BTreeSet::new();
        for (prepared, method) in requests {
            let (target, _, _) = harness
                .worker_service
                .bound_invocation_target(
                    harness.component_id,
                    &harness.agent_type_name,
                    Some(&harness.constructor()),
                    AgentBinding::Constructor,
                    &prepared,
                    method,
                    &AuthCtx::System,
                    Surface::Rest,
                )
                .await
                .unwrap();
            let mut start = InvocationStart {
                method_name: Some(method.into()),
                idempotency_key: Some(raw.clone().into()),
                request_key: Some(prepared.clone().into()),
                environment_id: Some(harness.environment_id.into()),
                mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32,
                ..Default::default()
            };
            target.apply(&mut start);
            let _ = harness
                .worker_service
                .invoke_agent_session(
                    start,
                    Box::pin(stream::empty()),
                    true,
                    AuthCtx::System,
                    Surface::Rest,
                )
                .await
                .unwrap();
            let (owner, admitted) = harness
                .worker_client
                .invocation_session_starts()
                .last()
                .unwrap()
                .clone();
            assert!(owners.insert(owner));
            assert_eq!(
                owner,
                AgentId::ephemeral_invocation(
                    harness.environment_id,
                    test_type_id(),
                    &prepared.owner_key(method)
                )
            );
            assert_eq!(
                InvocationRequestKey::try_from(admitted.request_key.clone().unwrap()).unwrap(),
                prepared
            );
            assert_eq!(admitted.idempotency_key, Some(raw.clone().into()));
            let _ = harness
                .worker_service
                .invoke_agent_session(
                    admitted,
                    Box::pin(stream::empty()),
                    true,
                    AuthCtx::System,
                    Surface::Rest,
                )
                .await
                .unwrap();
            assert_eq!(
                harness
                    .worker_client
                    .invocation_session_starts()
                    .last()
                    .unwrap()
                    .0,
                owner
            );
        }
        assert_eq!(owners.len(), 5);
    }

    #[test]
    async fn ephemeral_lookup_accepts_the_final_invocation_identity() {
        let harness = RestHarness::new(AgentMode::Ephemeral);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let idempotency_key = IdempotencyKey::fresh();
        let agent_id = AgentId::ephemeral_invocation(
            harness.environment_id,
            test_type_id(),
            &IdempotencyKey::fresh(),
        );

        harness
            .worker_service
            .lookup_agent_invocation(
                InvocationStart {
                    target: Some(AgentTarget::Id(agent_id).try_into().unwrap()),
                    environment_id: Some(harness.environment_id.into()),
                    idempotency_key: Some(idempotency_key.clone().into()),
                    request_key: Some(InvocationRequestKey::external(None, None).into()),
                    ..Default::default()
                },
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();

        let (routed_agent_id, start) = harness.worker_client.invocation_session_start();
        assert_eq!(routed_agent_id, agent_id);
        assert_eq!(start.target_agent_id(), Some(&agent_id.into()));
        assert_eq!(start.idempotency_key, Some(idempotency_key.into()));
        assert_eq!(
            start.mode(),
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup
        );
        assert_eq!(
            start.freshness_disposition(),
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
        );
    }

    /// Unrelated keyless requests receive distinct prepared seeds in both invocation modes.
    #[test]
    async fn keyless_invocations_are_each_given_their_own_key() {
        let harness = RestHarness::new(AgentMode::Durable);

        // Twice per mode, not once each: a mint that handed every request of one
        // mode the same constant would still look fine across two different
        // modes, and only collides with itself.
        for mode in [AgentInvocationMode::Await, AgentInvocationMode::Schedule] {
            for _ in 0..2 {
                let mut request = harness.invoke_request();
                request.mode = mode.clone();
                harness
                    .invoke_rest(request, None, AuthCtx::system())
                    .await
                    .unwrap();
            }
        }

        let keys: Vec<IdempotencyKey> = harness
            .worker_client
            .invocations()
            .into_iter()
            .map(|(_, key, _)| key)
            .collect();

        assert_eq!(keys.len(), 4);
        let distinct: BTreeSet<&str> = keys.iter().map(|key| key.value.as_str()).collect();
        assert_eq!(
            distinct.len(),
            4,
            "unrelated invocations must not be handed the same key, or one would \
             join another instead of running: {keys:?}"
        );
    }

    #[test]
    async fn durable_rest_paths_use_keyed_agent_ids() {
        let harness = RestHarness::new(AgentMode::Durable);

        let upsert_response = harness
            .worker_service
            .upsert_agent_rest(
                harness.environment_id,
                &harness.agent_type_name,
                AgentKeyRequest {
                    parameters: empty_json_tuple(),
                },
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let invoke_response = harness
            .invoke_rest(harness.invoke_request(), None, AuthCtx::system())
            .await
            .unwrap();

        let expected = AgentId::keyed(harness.environment_id, test_type_id(), &harness.agent_key());
        assert_eq!(upsert_response.agent_id, expected);
        assert_eq!(harness.worker_client.created_agent_id(), expected);
        assert_eq!(invoke_response.agent_id, expected);
        assert_eq!(harness.worker_client.invoked_agent_id(), expected);
        assert_eq!(
            harness.worker_client.invocations()[0].2,
            InvocationFreshnessDisposition::MayExist
        );
        assert_eq!(
            *harness
                .worker_client
                .creating_ignore_already_existing
                .lock()
                .unwrap(),
            vec![true],
            "an upsert joins the keyed agent when it exists"
        );
    }

    #[test]
    async fn unknown_agent_ids_require_environment_access_before_tag_resolution() {
        use golem_common::model::card::owner::EnvironmentOwnerPattern;
        use golem_common::model::card::{EnvironmentResourcePattern, EnvironmentVerb};

        let harness = RestHarness::new(AgentMode::Durable);
        let environment_permission = PermissionTarget::Environment(ClassPermissionTarget {
            owner: EnvironmentOwnerPattern::AnyEnvironments,
            verb: Some(EnvironmentVerb::View),
            resource: EnvironmentResourcePattern::Any,
        });
        let agent_permission = PermissionTarget::Agent(ClassPermissionTarget {
            owner: AgentOwnerPattern::AnyAgents,
            verb: None,
            resource: AgentResourcePattern::Any,
        });
        let agent_only = auth_ctx_with_permissions(vec![agent_permission.clone()]);
        let authorized =
            auth_ctx_with_permissions(vec![environment_permission.clone(), agent_permission]);
        let environment_only = auth_ctx_with_permissions(vec![environment_permission]);
        for tag in [42, 43, 98765, 0] {
            let agent = harness.owned(&AgentId::from_parts(tag, 123));
            for auth in [
                agent_only.clone(),
                environment_only.clone(),
                auth_ctx_with_permissions(vec![]),
            ] {
                let service = &harness.worker_service;
                let tool = ToolName::try_from("weather").unwrap();
                let key = IdempotencyKey::new("denied".to_string());
                let errors = [
                    service
                        .list_invocations(
                            agent.environment_id,
                            &agent.agent_id,
                            Default::default(),
                            auth.clone(),
                            Surface::Rest,
                        )
                        .await
                        .unwrap_err(),
                    service
                        .lookup_invocations(
                            agent.environment_id,
                            Some(&agent.agent_id),
                            &key,
                            None,
                            None,
                            None,
                            auth.clone(),
                            Surface::Rest,
                        )
                        .await
                        .unwrap_err(),
                    service
                        .lookup_invocations(
                            agent.environment_id,
                            Some(&agent.agent_id),
                            &key,
                            None,
                            Some(&tool),
                            None,
                            auth.clone(),
                            Surface::Rest,
                        )
                        .await
                        .unwrap_err(),
                    service
                        .fork_worker(
                            &agent,
                            None,
                            OplogIndex::INITIAL,
                            None,
                            None,
                            auth.clone(),
                            Surface::Rest,
                        )
                        .await
                        .unwrap_err(),
                    service
                        .update(
                            &agent,
                            AgentUpdateMode::Automatic,
                            ComponentRevision::INITIAL,
                            false,
                            None,
                            None,
                            auth.clone(),
                            Surface::Rest,
                        )
                        .await
                        .unwrap_err(),
                    service
                        .revert_worker(
                            &agent,
                            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                                last_oplog_index: OplogIndex::INITIAL,
                            }),
                            None,
                            auth.clone(),
                            Surface::Rest,
                            RequestOrigin::EntryPoint,
                        )
                        .await
                        .unwrap_err(),
                    service
                        .tool_target(
                            agent.environment_id,
                            Some(agent.agent_id),
                            &InvocationRequestKey::external(None, Some(&key)),
                            "weather",
                            &[],
                            &empty_constructor_parameters(),
                            AgentVerb::Invoke,
                            &auth,
                            Surface::Rest,
                        )
                        .await
                        .unwrap_err(),
                    service
                        .describe_tool_rest(
                            agent.environment_id,
                            NativeToolDescribeRequest {
                                agent_id: Some(agent.agent_id),
                                tool_name: "weather".into(),
                            },
                            auth,
                            Surface::Rest,
                        )
                        .await
                        .unwrap_err(),
                ];
                for error in errors {
                    if tag == 98765 && matches!(error, WorkerServiceError::AgentNotFound(_)) {
                        continue;
                    }
                    assert!(
                        matches!(&error, WorkerServiceError::AgentAccessDenied { agent_id, .. } if *agent_id == agent.agent_id)
                            || matches!(
                                error,
                                WorkerServiceError::RegistryServiceError(
                                    RegistryServiceError::Unauthorized(_)
                                )
                            ),
                        "tag={tag}: {error:?}"
                    );
                }
            }
            for (auth, allowed) in [
                (authorized.clone(), true),
                (agent_only.clone(), false),
                (environment_only.clone(), tag != 42),
                (auth_ctx_with_permissions(vec![]), false),
            ] {
                let read = harness
                    .worker_service
                    .get_metadata(&agent, None, auth.clone(), Surface::Rest)
                    .await;
                let delete = harness
                    .worker_service
                    .delete(&agent, None, auth, Surface::Rest, RequestOrigin::EntryPoint)
                    .await;
                for error in [read.unwrap_err(), delete.unwrap_err()] {
                    if allowed {
                        assert!(
                            matches!(error, WorkerServiceError::AgentNotFound(_)),
                            "tag={tag}: {error:?}"
                        );
                    } else {
                        assert!(
                            matches!(error, WorkerServiceError::AgentAccessDenied { .. }),
                            "tag={tag}: {error:?}"
                        );
                    }
                }
            }
        }
        let missing_environment_agent = OwnedAgentId {
            environment_id: EnvironmentId::new(),
            agent_id: AgentId::from_parts(42, 123),
        };
        for auth in [authorized, auth_ctx_with_permissions(vec![])] {
            let read = harness
                .worker_service
                .get_metadata(
                    &missing_environment_agent,
                    None,
                    auth.clone(),
                    Surface::Rest,
                )
                .await;
            let delete = harness
                .worker_service
                .delete(
                    &missing_environment_agent,
                    None,
                    auth,
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await;
            for error in [read.unwrap_err(), delete.unwrap_err()] {
                assert!(
                    matches!(error, WorkerServiceError::AgentAccessDenied { agent_id, .. } if agent_id == missing_environment_agent.agent_id),
                    "{error:?}"
                );
            }
        }
        assert!(
            harness
                .worker_client
                .deleted_agent_ids
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    /// A denied read or cancel of an invocation, or completion of a promise, gets the REST answer
    /// of an unknown ID of that kind, with the ID that the request names, whether the agent exists
    /// or not; an operation on the agent keeps the answer of an unknown agent (5.3 Rule 21, D27).
    #[test]
    async fn a_denied_invocation_or_promise_id_gets_the_answer_of_an_unknown_one() {
        use crate::api::common::{ApiEndpointError, RestDenials};
        use golem_common::model::authority::DesignatedKind;
        use golem_common::model::card::owner::EnvironmentOwnerPattern;
        use golem_common::model::card::{EnvironmentResourcePattern, EnvironmentVerb};
        use golem_common::model::{InvocationId, OwnedInvocationId, PromiseId};
        use golem_service_base::model::auth::denial::{DenialRenderer, UnknownId};

        /// The code and text of the REST answer.
        fn answer(error: ApiEndpointError) -> (String, String) {
            match error {
                ApiEndpointError::NotFound(body) => (body.0.code, body.0.error),
                other => panic!("expected a not-found answer, got {other:?}"),
            }
        }

        let environment_only =
            auth_ctx_with_permissions(vec![PermissionTarget::Environment(ClassPermissionTarget {
                owner: EnvironmentOwnerPattern::AnyEnvironments,
                verb: Some(EnvironmentVerb::View),
                resource: EnvironmentResourcePattern::Any,
            })]);
        let agent_only =
            auth_ctx_with_permissions(vec![PermissionTarget::Agent(ClassPermissionTarget {
                owner: AgentOwnerPattern::AnyAgents,
                verb: None,
                resource: AgentResourcePattern::Any,
            })]);
        for exists in [false, true] {
            let harness = RestHarness::new(AgentMode::Durable);
            if exists {
                harness
                    .worker_client
                    .set_metadata_component_revision(harness.component_revision);
            }
            let agent = harness.some_agent_id();
            let invocation = OwnedInvocationId::new(agent.agent_id, InvocationId(Uuid::new_v4()));
            let promise = PromiseId {
                agent_id: agent.agent_id,
                fingerprint: AgentFingerprint::new(),
                oplog_idx: OplogIndex::from_u64(7),
            };
            // A caller with a grant on every agent may act on an existing one, so it is denied
            // only for a missing agent, where the environment decides.
            let mut denied = vec![auth_ctx_with_permissions(vec![]), environment_only.clone()];
            if !exists {
                denied.push(agent_only.clone());
            }
            for (caller, auth) in denied.into_iter().enumerate() {
                let service = &harness.worker_service;
                let case = format!("exists={exists}, caller={caller}");
                let unknown_invocation = answer(
                    RestDenials.unknown(&UnknownId::new(DesignatedKind::Invocation, &invocation)),
                );
                let read = service
                    .get_invocation(
                        agent.environment_id,
                        &invocation,
                        ClaimVisibility::Hidden,
                        auth.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(answer(read.into()), unknown_invocation, "read, {case}");
                let cancel = service
                    .cancel_invocation_by_id(
                        agent.environment_id,
                        &invocation,
                        auth.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(answer(cancel.into()), unknown_invocation, "cancel, {case}");
                let complete = service
                    .complete_promise(
                        agent.environment_id,
                        promise.clone(),
                        Vec::new(),
                        auth.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    answer(complete.into()),
                    answer(RestDenials.unknown(&UnknownId::new(DesignatedKind::Promise, &promise))),
                    "complete, {case}"
                );
                let delete = service
                    .delete(&agent, None, auth, Surface::Rest, RequestOrigin::EntryPoint)
                    .await
                    .unwrap_err();
                assert_eq!(
                    answer(delete.into()),
                    answer(
                        RestDenials.unknown(&UnknownId::new(DesignatedKind::Agent, agent.agent_id))
                    ),
                    "delete, {case}"
                );
            }
        }
    }

    /// #3133's answer survives the routing layer, which is the whole point of
    /// settling existence with a read.
    ///
    /// Issue #2404 was a user deleting an agent that did not exist and being
    /// told it worked. #3133 made that an error. A retried *delete* cannot keep
    /// that promise — `delete_worker_internal` opens with a metadata lookup, so
    /// "I already deleted it" and "it was never here" arrive identically — so
    /// `delete` asks first, with a read, and refuses before dispatching
    /// anything.
    ///
    /// The second assertion is the load-bearing one: it is not enough to return
    /// the right error, nothing may go out at all. A dispatched delete is a
    /// delete that can be retried, and a retry is what turns this answer into a
    /// success.
    #[test]
    async fn deleting_an_agent_that_never_existed_still_reports_it_missing() {
        let harness = RestHarness::new(AgentMode::Durable);

        let err = harness
            .worker_service
            .delete(
                &harness.some_agent_id(),
                None,
                AuthCtx::system(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .expect_err("deleting an agent that is not there must fail");

        // Both spellings of the same condition: `RecordingWorkerClient` reports a
        // missing agent as `AgentNotFound`, while the real client maps the
        // executor's failure through `err.into()` and lands on `GolemError`.
        assert!(
            matches!(
                err,
                WorkerServiceError::AgentNotFound(_)
                    | WorkerServiceError::GolemError(WorkerExecutorError::AgentNotFound { .. })
            ),
            "expected AgentNotFound, got {err:?}"
        );
        assert!(
            harness
                .worker_client
                .deleted_agent_ids
                .lock()
                .unwrap()
                .is_empty(),
            "the read already answered, so no delete may be dispatched to be retried"
        );
    }

    /// The other half: an agent that is there is still deleted, and the delete
    /// really does reach the client rather than being swallowed by the check.
    #[test]
    async fn deleting_an_existing_agent_dispatches_the_delete() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(ComponentRevision::INITIAL);
        let agent_id = harness.some_agent_id();

        harness
            .worker_service
            .delete(
                &agent_id,
                None,
                AuthCtx::system(),
                Surface::Rest,
                RequestOrigin::EntryPoint,
            )
            .await
            .unwrap();

        assert_eq!(
            *harness.worker_client.deleted_agent_ids.lock().unwrap(),
            vec![agent_id.agent_id]
        );
    }

    async fn tool_description_harness() -> (RestHarness, Arc<StaticComponentService>) {
        use golem_common::model::tool::{
            RegisteredTool, ToolDeploymentState, ToolProvisionConfig, ToolSource,
        };
        use golem_common::schema::tool::{CommandNode, CommandTree, Doc, Globals, Tool};
        use std::collections::BTreeMap;

        let mut harness =
            RestHarness::new_with_pinned_and_latest_output(OutputSchema::Unit, OutputSchema::Unit);
        let components = harness
            .worker_service
            .component_service
            .get_all_revisions(harness.component_id)
            .await
            .unwrap();
        let component = components.first().unwrap();
        let tool_name = ToolName::try_from("weather").unwrap();
        let definition = Tool {
            version: "1.0.0".into(),
            requires_filesystem: false,
            http_mount: None,
            schema: SchemaGraph::empty(),
            commands: CommandTree {
                nodes: vec![CommandNode {
                    name: "weather".into(),
                    aliases: vec![],
                    doc: Doc::default(),
                    http: None,
                    globals: Globals::default(),
                    subcommands: vec![],
                    body: None,
                }],
            },
        };
        let registered = RegisteredTool {
            declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
            type_id: golem_common::model::type_id::TypeId::try_from(1_u32).unwrap(),
            registration: golem_common::model::tool::ToolRegistration {
                name: tool_name.clone(),
                deployment_revision: DeploymentRevision::INITIAL,
                shell: false,
                release_id: None,
                definition: definition.clone(),
                configuration: golem_common::model::tool::ToolDeclarationConfig {
                    tools: Default::default(),
                    provision: ToolProvisionConfig::default(),
                    binding: Default::default(),
                    initial_permissions: Default::default(),
                },
                source: ToolSource::Component {
                    component_id: component.id,
                    component_revision: component.revision,
                    component_name: component.component_name.clone(),
                },
                owner_account_id: component.account_id,
                owner_account_email: component.account_email.clone(),
                metadata_version: "0.1.0".into(),
                metadata_digest: Default::default(),
                initial_card: None,
            },
        };
        let mut state = ToolDeploymentState {
            deployment_revision: DeploymentRevision::INITIAL,
            registered_tools: BTreeMap::from([(tool_name.clone(), registered.clone())]),
            tool_bindings: BTreeMap::new(),
            mcp_imports: Vec::new(),
            registered_tool_middlewares: BTreeMap::new(),
            tool_declaration_middleware_chains: BTreeMap::new(),
            tool_middleware_configuration: Default::default(),
        };
        for owner in [
            ToolBindingOwner::ComponentBaseline {
                component_id: component.id,
            },
            ToolBindingOwner::AgentType {
                agent_type_name: harness.agent_type_name.clone(),
            },
        ] {
            state
                .tool_bindings
                .insert(owner, std::collections::BTreeSet::from([tool_name.clone()]));
        }
        let mut effective_definition = definition;
        effective_definition.commands.nodes[0].doc.summary = "declaration middleware".into();
        state.tool_declaration_middleware_chains.insert(
            tool_name.clone(),
            golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain {
                deployment_revision: state.deployment_revision,
                tool_name,
                effective_definition,
                occurrences: vec![],
            },
        );
        harness.set_tool_deployment(state.clone());
        let service = Arc::new(StaticComponentService {
            components,
            tool_state: Some(state),
            tool_queries: Mutex::new(vec![]),
            revision_gate: Mutex::new(None),
        });
        harness.worker_service.component_service = service.clone();
        (harness, service)
    }

    #[test]
    async fn native_tool_requests_reject_obsolete_component_selectors() {
        let harness = RestHarness::new(AgentMode::Durable);
        let mut invocation = serde_json::to_value(harness.tool_request()).unwrap();
        invocation["componentId"] = serde_json::json!(harness.component_id);
        assert!(serde_json::from_value::<NativeToolInvocationRequest>(invocation).is_err());
        assert!(
            serde_json::from_value::<NativeToolDescribeRequest>(serde_json::json!({
                "toolName": "weather", "componentId": harness.component_id,
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<NativeToolDescribeRequest>(serde_json::json!({
                "toolName": "weather", "agentId": harness.keyed_agent_id(),
            }))
            .is_ok()
        );
    }

    #[test]
    async fn standalone_admission_and_reconnect_check_the_consumer_command_and_actual_arguments() {
        use golem_common::model::card::owner::ToolOwnerPattern;
        use golem_common::model::card::{ToolResourcePattern, ToolVerb};
        use golem_common::schema::tool::{Doc, Positional};
        let mut harness = RestHarness::new(AgentMode::Durable);
        let identity = harness
            .registry
            .get_environment_owner(harness.environment_id)
            .await
            .unwrap();
        let mut definition = weather_tool_definition();
        definition.commands.nodes[1]
            .body
            .as_mut()
            .unwrap()
            .positionals
            .fixed
            .push(Positional {
                name: "city".into(),
                doc: Doc::default(),
                value_name: None,
                type_: SchemaType::string(),
                default: None,
                required: true,
                accepts_stdio: false,
            });
        let resource =
            ToolResourcePattern::parse_with_definition("current London", Some(&definition))
                .unwrap();
        let permission = PermissionTarget::Tool(ClassPermissionTarget {
            owner: ToolOwnerPattern::Tool {
                account: identity.account_email,
                application: identity.application_name,
                environment: identity.environment_name,
                tool: "weather".into(),
            },
            verb: Some(ToolVerb::Invoke),
            resource,
        });
        let bob = auth_ctx_with_permissions(vec![permission.clone()]);
        let mut view_permission = permission.clone();
        if let PermissionTarget::Tool(target) = &mut view_permission {
            target.verb = Some(ToolVerb::View);
        }
        let auth = auth_ctx_with_permissions(vec![permission]);
        let read_only = AuthCtx::agent_with_effective_surface(
            auth.access_account_id(),
            auth.access_account_email().unwrap().clone(),
            EffectiveSurface {
                source_card_ids: Vec::new(),
                lower: vec![GrantSurface {
                    positive: vec![view_permission],
                    negative: Vec::new(),
                }],
                upper: Vec::new(),
            },
        );
        let mut state = harness
            .worker_service
            .agent_types
            .tool_deployment(harness.environment_id)
            .await
            .unwrap()
            .unwrap();
        let name = ToolName::try_from("weather").unwrap();
        state
            .registered_tools
            .get_mut(&name)
            .unwrap()
            .registration
            .definition = definition.clone();
        state
            .tool_declaration_middleware_chains
            .get_mut(&name)
            .unwrap()
            .effective_definition = definition.clone();
        let mut other = state.registered_tools[&name].clone();
        other.registration.name = ToolName::try_from("renamed-weather").unwrap();
        other.registration.definition.commands.nodes[0].name = "renamed-weather".into();
        state.tool_declaration_middleware_chains.insert(
            other.registration.name.clone(),
            golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain {
                deployment_revision: state.deployment_revision,
                tool_name: other.registration.name.clone(),
                effective_definition: other.registration.definition.clone(),
                occurrences: vec![],
            },
        );
        state
            .registered_tools
            .insert(other.registration.name.clone(), other);
        harness.set_tool_deployment(state);
        for (tool, path, city, allowed) in [
            ("weather", "current", "London", true),
            ("weather", "now", "London", true),
            ("weather", "current", "Paris", false),
            ("renamed-weather", "current", "London", false),
        ] {
            let mut request = harness.tool_request();
            request.mode = NativeToolInvocationMode::Schedule;
            request.tool_name = tool.into();
            request.command_path = vec![path.into()];
            request.input = Some(
                TypedSchemaValue::new(
                    definition.canonical_input_record_schema(1).unwrap(),
                    SchemaValue::Record {
                        fields: vec![SchemaValue::String(city.into())],
                    },
                )
                .try_into()
                .unwrap(),
            );
            let result = harness
                .worker_service
                .invoke_tool_rest(
                    harness.environment_id,
                    request,
                    None,
                    auth.clone(),
                    Surface::Rest,
                )
                .await;
            assert_eq!(result.is_ok(), allowed, "{tool} {path} {city}: {result:?}");
            if !allowed {
                assert!(
                    matches!(
                        result,
                        Err(WorkerServiceError::AuthError(
                            AuthServiceError::Unauthorized(_)
                        ))
                    ),
                    "refusal must be authorization, not schema or discovery failure"
                );
            }
        }
        assert_eq!(harness.worker_client.invocation_session_start_count(), 2);
        assert!(
            harness
                .worker_service
                .describe_tool_rest(
                    harness.environment_id,
                    NativeToolDescribeRequest {
                        agent_id: None,
                        tool_name: "weather".into(),
                    },
                    auth.clone(),
                    Surface::Rest
                )
                .await
                .is_err(),
            "invoke must not imply view"
        );
        let london = TypedSchemaValue::new(
            definition.canonical_input_record_schema(1).unwrap(),
            SchemaValue::Record {
                fields: vec![SchemaValue::String("London".into())],
            },
        );
        assert!(
            harness
                .worker_service
                .invoke_agent_session(
                    InvocationStart {
                        environment_id: Some(harness.environment_id.into()),
                        mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await
                            as i32,
                        caller: Some(harness.worker_service.rest_caller(&auth).into()),
                        external_tool: Some(
                            golem_api_grpc::proto::golem::worker::ExternalToolInvocation {
                                tool_name: "weather".into(),
                                command_path: vec!["current".into()],
                                input: Some(london.try_into().unwrap()),
                                stdin: true,
                                fresh_owner: true,
                                admitted_activation: Some(vec![0xff]),
                                ..Default::default()
                            }
                        ),
                        ..Default::default()
                    },
                    Box::pin(stream::empty()),
                    false,
                    auth.clone(),
                    Surface::Attach,
                )
                .await
                .is_ok()
        );
        harness
            .worker_client
            .set_metadata_component_revision(ComponentRevision::INITIAL);
        let (agent_id, start) = harness
            .worker_client
            .invocation_session_starts()
            .last()
            .unwrap()
            .clone();
        assert!(start.external_tool.as_ref().unwrap().stdin);
        let mut existing = harness
            .worker_client
            .get_metadata(&agent_id, harness.environment_id, false, AuthCtx::system())
            .await
            .unwrap();
        let pin = existing.standalone_tool.as_ref().unwrap();
        let admitted: (
            EnvironmentIdentity,
            golem_common::model::tool::ToolActivationSnapshot,
        ) = golem_common::serialization::deserialize(
            start
                .external_tool
                .as_ref()
                .unwrap()
                .admitted_activation
                .as_ref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(admitted, (pin.consumer.clone(), pin.activation.clone()));
        let invocation_id = existing.standalone_tool.as_ref().unwrap().invocation_id;
        assert!(
            existing.standalone_tool_input.is_none(),
            "ordinary metadata must not read accepted input"
        );
        let evidence = golem_api_grpc::proto::golem::workerexecutor::v1::StandaloneToolInput {
            agent_id: Some(agent_id.into()),
            environment_id: Some(harness.environment_id.into()),
            agent_fingerprint: Some(existing.metadata.fingerprint.0.into()),
            invocation_id: Some(invocation_id.into()),
            input: Some(
                harness.worker_client.standalone_inputs.lock().unwrap()[&agent_id]
                    .input
                    .clone()
                    .try_into()
                    .unwrap(),
            ),
            stdin: true,
        };
        for field in 0..5 {
            let mut invalid = evidence.clone();
            match field {
                0 => invalid.agent_id = None,
                1 => invalid.environment_id = Some(EnvironmentId::new().into()),
                2 => invalid.agent_fingerprint = Some(AgentFingerprint::new().0.into()),
                3 => invalid.invocation_id = Some(golem_common::model::InvocationId::new().into()),
                _ => invalid.input = None,
            }
            assert!(
                existing.set_standalone_tool_input(Some(invalid)).is_err(),
                "accepted input evidence must match its owner, environment, incarnation and invocation"
            );
        }
        // The accepted invocation has stdin; both resume operations retain its input/control rights.
        existing.set_standalone_tool_input(Some(evidence)).unwrap();
        harness
            .worker_client
            .retained_metadata
            .lock()
            .unwrap()
            .insert(agent_id, existing.clone());
        let mut state = harness
            .worker_service
            .agent_types
            .tool_deployment(harness.environment_id)
            .await
            .unwrap()
            .unwrap();
        state.registered_tools.clear();
        state.tool_declaration_middleware_chains.clear();
        harness.set_tool_deployment(state);
        let resume = ResumeAttach {
            agent_id: Some(agent_id.into()),
            environment_id: Some(harness.environment_id.into()),
            idempotency_key: Some(invocation_id.into()),
            expected_callee_fingerprint: Some(existing.metadata.fingerprint.0.into()),
            operation: ResumeOperation::Resume as i32,
            ..Default::default()
        };
        let input_reads = || {
            harness
                .worker_client
                .effects
                .lock()
                .unwrap()
                .iter()
                .filter(|effect| **effect == "accepted_tool_input")
                .count()
        };
        let reads_before_denial = input_reads();
        for operation in [ResumeOperation::Resume, ResumeOperation::Takeover] {
            let mut bob_resume = resume.clone();
            bob_resume.operation = operation as i32;
            assert!(
                matches!(
                    harness
                        .worker_service
                        .resume_agent_session(
                            bob_resume,
                            Box::pin(stream::empty()),
                            bob.clone(),
                            Surface::Attach,
                        )
                        .await,
                    Err(WorkerServiceError::AuthError(
                        AuthServiceError::Unauthorized(_)
                    ))
                ),
                "Bob's equivalent narrow grant cannot control Alice's accepted invocation"
            );
        }
        assert_eq!(
            input_reads(),
            reads_before_denial,
            "starter denial must precede accepted payload reads"
        );
        assert!(
            harness
                .worker_client
                .invocation_session_resumes
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(
            harness
                .worker_service
                .resume_agent_session(
                    resume.clone(),
                    Box::pin(stream::empty()),
                    auth.clone(),
                    Surface::Attach,
                )
                .await
                .is_ok(),
            "the narrow current London grant must reconnect without discovery"
        );
        assert!(
            existing
                .standalone_tool
                .as_ref()
                .unwrap()
                .caller
                .is_same_starter(&harness.worker_service.rest_caller(&read_only))
        );
        assert!(
            matches!(
                harness
                    .worker_service
                    .resume_agent_session(
                        resume.clone(),
                        Box::pin(stream::empty()),
                        read_only,
                        Surface::Attach,
                    )
                    .await,
                Err(WorkerServiceError::AuthError(
                    AuthServiceError::Unauthorized(_)
                ))
            ),
            "view access cannot upgrade to an input/control attachment, even for Alice"
        );
        let paris = TypedSchemaValue::new(
            definition.canonical_input_record_schema(1).unwrap(),
            SchemaValue::Record {
                fields: vec![SchemaValue::String("Paris".into())],
            },
        );
        existing.standalone_tool_input.as_mut().unwrap().input = paris;
        harness
            .worker_client
            .retained_metadata
            .lock()
            .unwrap()
            .insert(agent_id, existing.clone());
        assert!(matches!(
            harness
                .worker_service
                .authorize_tool_resume(
                    &existing,
                    invocation_id,
                    existing.metadata.fingerprint,
                    &auth,
                    Surface::Attach,
                )
                .await,
            Err(WorkerServiceError::AuthError(
                AuthServiceError::Unauthorized(_)
            ))
        ));
        existing.standalone_tool_input.as_mut().unwrap().stdin = false;
        harness
            .worker_client
            .retained_metadata
            .lock()
            .unwrap()
            .insert(agent_id, existing.clone());
        assert!(
            matches!(
                harness
                    .worker_service
                    .authorize_tool_resume(
                        &existing,
                        invocation_id,
                        existing.metadata.fingerprint,
                        &auth,
                        Surface::Attach,
                    )
                    .await,
                Err(WorkerServiceError::AuthError(
                    AuthServiceError::Unauthorized(_)
                ))
            ),
            "no stdin does not turn Resume into a read-only connection mode"
        );
        assert!(matches!(
            harness
                .worker_service
                .authorize_tool_resume(
                    &existing,
                    invocation_id,
                    existing.metadata.fingerprint,
                    &scoped_invocation_auth(),
                    Surface::Attach,
                )
                .await,
            Err(WorkerServiceError::AuthError(
                AuthServiceError::Unauthorized(_)
            ))
        ));
        assert!(
            harness
                .worker_service
                .authorize_tool_resume(
                    &existing,
                    invocation_id,
                    existing.metadata.fingerprint,
                    &AuthCtx::system(),
                    Surface::Attach,
                )
                .await
                .is_ok()
        );
        assert!(
            harness
                .worker_service
                .authorize_tool_resume(
                    &existing,
                    invocation_id,
                    AgentFingerprint::new(),
                    &AuthCtx::system(),
                    Surface::Attach,
                )
                .await
                .is_err()
        );
        assert!(
            harness
                .worker_service
                .authorize_tool_resume(
                    &existing,
                    golem_common::model::InvocationId::new(),
                    existing.metadata.fingerprint,
                    &AuthCtx::system(),
                    Surface::Attach,
                )
                .await
                .is_err()
        );
        existing.standalone_tool_input = None;
        harness
            .worker_client
            .retained_metadata
            .lock()
            .unwrap()
            .insert(agent_id, existing.clone());
        let reads_before_metadata = input_reads();
        assert!(
            harness
                .worker_client
                .get_metadata(&agent_id, harness.environment_id, false, AuthCtx::system(),)
                .await
                .is_ok(),
            "ordinary metadata remains available without accepted input evidence"
        );
        assert_eq!(input_reads(), reads_before_metadata);
        assert!(
            harness
                .worker_service
                .authorize_tool_resume(
                    &existing,
                    invocation_id,
                    existing.metadata.fingerprint,
                    &AuthCtx::system(),
                    Surface::Attach,
                )
                .await
                .is_err(),
            "missing accepted payload evidence must fail closed even for System"
        );
    }

    #[test]
    async fn standalone_tool_retries_use_the_retained_consumer_pin_after_declaration_removal() {
        let mut harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(ComponentRevision::INITIAL);
        let mut request = harness.tool_request();
        request.mode = NativeToolInvocationMode::Schedule;
        let auth = scoped_invocation_auth();
        harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request.clone(),
                Some(RestHarness::tool_key()),
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let first = harness.worker_client.invocation_session_start();
        let pin = harness.worker_client.standalone_pins.lock().unwrap()[&first.0].clone();
        let mut state = harness
            .worker_service
            .agent_types
            .tool_deployment(harness.environment_id)
            .await
            .unwrap()
            .unwrap();
        state.registered_tools.clear();
        state.tool_bindings.clear();
        harness.set_tool_deployment(state);
        harness.worker_service.component_service = Arc::new(StaticComponentService {
            components: vec![],
            tool_state: None,
            tool_queries: Mutex::new(vec![]),
            revision_gate: Mutex::new(None),
        });
        harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request,
                Some(RestHarness::tool_key()),
                auth,
                Surface::Rest,
            )
            .await
            .unwrap();
        let starts = harness.worker_client.invocation_session_starts();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0].0, starts[1].0);
        assert_eq!(starts[0].1.idempotency_key, starts[1].1.idempotency_key);
        assert_eq!(
            starts[1].1.component_owner_account_id,
            Some(pin.consumer.account_id.into())
        );
        assert!(starts[1].1.component_id.is_none());
    }

    #[test]
    async fn standalone_tools_route_in_the_consumer_without_loading_an_implementation_component() {
        use golem_common::model::tool::{HostToolId, ToolSource};
        for source in [
            ToolSource::Host {
                host_tool_id: HostToolId::try_from("native".to_string()).unwrap(),
                implementation_version: "1".into(),
            },
            ToolSource::Component {
                component_id: ComponentId::new(),
                component_revision: ComponentRevision::INITIAL,
                component_name: ComponentName("foreign-release".into()),
            },
        ] {
            let mut harness = RestHarness::new(AgentMode::Durable);
            let mut state = harness
                .worker_service
                .agent_types
                .tool_deployment(harness.environment_id)
                .await
                .unwrap()
                .unwrap();
            let name = ToolName::try_from("weather").unwrap();
            let registration = &mut state.registered_tools.get_mut(&name).unwrap().registration;
            registration.source = source;
            registration.owner_account_id = AccountId::new();
            registration.owner_account_email = AccountEmail::new("publisher@example.com");
            state.tool_bindings.clear();
            harness.set_tool_deployment(state);
            harness.worker_service.component_service = Arc::new(StaticComponentService {
                components: vec![],
                tool_state: None,
                tool_queries: Mutex::new(vec![]),
                revision_gate: Mutex::new(None),
            });
            let mut request = harness.tool_request();
            request.mode = NativeToolInvocationMode::Schedule;
            harness
                .worker_service
                .invoke_tool_rest(
                    harness.environment_id,
                    request,
                    None,
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .unwrap();
            let starts = harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap();
            let start = &starts[0].1;
            assert!(start.component_id.is_none());
            assert_eq!(start.environment_id, Some(harness.environment_id.into()));
            assert_eq!(
                start.component_owner_account_id,
                Some(
                    harness
                        .registry
                        .resolved
                        .registered_agent_type
                        .implemented_by
                        .account_id
                        .into()
                )
            );
        }
    }

    #[test]
    async fn describe_tool_uses_declaration_definition_for_standalone_and_hosted_calls() {
        let (harness, components) = tool_description_harness().await;
        let request = NativeToolDescribeRequest {
            agent_id: None,
            tool_name: "weather".into(),
        };
        let described = harness
            .worker_service
            .describe_tool_rest(
                harness.environment_id,
                request.clone(),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(
            described.definition.commands.nodes[0].doc.summary,
            "declaration middleware"
        );
        assert_eq!(
            described.component_revision,
            Some(ComponentRevision::INITIAL)
        );
        harness
            .worker_client
            .set_metadata_component_revision(ComponentRevision::INITIAL);
        let mut agent_request = request;
        agent_request.agent_id = Some(harness.keyed_agent_id());
        let described = harness
            .worker_service
            .describe_tool_rest(
                harness.environment_id,
                agent_request,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(
            described.definition.commands.nodes[0].doc.summary,
            "declaration middleware"
        );
        assert_eq!(
            described.component_revision,
            Some(ComponentRevision::INITIAL)
        );
        assert_eq!(
            components
                .tool_queries
                .lock()
                .unwrap()
                .iter()
                .map(|(_, _, r)| *r)
                .collect::<Vec<_>>(),
            [ComponentRevision::INITIAL]
        );
        assert!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(harness.worker_client.invocations.lock().unwrap().is_empty());
    }

    #[test]
    async fn describe_tool_rejects_unauthorized_and_reserved_but_allows_unreachable_targets() {
        let (mut harness, components) = tool_description_harness().await;
        let mut request = NativeToolDescribeRequest {
            agent_id: None,
            tool_name: "weather".into(),
        };
        let auth = AuthCtx::agent_with_effective_surface(
            AccountId(Uuid::new_v4()),
            AccountEmail::new("denied@example.com"),
            EffectiveSurface {
                source_card_ids: vec![],
                lower: vec![],
                upper: vec![],
            },
        );
        assert!(
            harness
                .worker_service
                .describe_tool_rest(harness.environment_id, request.clone(), auth, Surface::Rest)
                .await
                .is_err()
        );
        assert!(components.tool_queries.lock().unwrap().is_empty());
        assert!(harness.worker_client.effects.lock().unwrap().is_empty());
        request.agent_id = Some(AgentId::from_parts(0, 1));
        assert!(
            harness
                .worker_service
                .describe_tool_rest(
                    harness.environment_id,
                    request.clone(),
                    AuthCtx::system(),
                    Surface::Rest
                )
                .await
                .is_err()
        );
        assert!(components.tool_queries.lock().unwrap().is_empty());
        let mut state = components.tool_state.clone().unwrap();
        state.tool_bindings.clear();
        harness.worker_service.component_service = Arc::new(StaticComponentService {
            components: components.components.clone(),
            tool_state: Some(state),
            tool_queries: Mutex::new(vec![]),
            revision_gate: Mutex::new(None),
        });
        for agent_id in [None, Some(harness.keyed_agent_id())] {
            request.agent_id = agent_id;
            let definition = harness
                .worker_service
                .describe_tool_rest(
                    harness.environment_id,
                    request.clone(),
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .unwrap();
            assert_eq!(
                definition.definition.commands.nodes[0].doc.summary,
                "declaration middleware"
            );
        }
        assert!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    async fn mcp_description_harness(
        statically_registered: bool,
        bound: bool,
    ) -> (
        RestHarness,
        Arc<crate::service::component::tests::TestRegistry>,
    ) {
        use crate::config::ComponentServiceConfig;
        use crate::service::component::RemoteComponentService;
        use crate::service::component::tests::TestRegistry;
        use golem_common::model::mcp_import::McpImport;

        let (mut harness, components) = tool_description_harness().await;
        let mut state = components.tool_state.clone().unwrap();
        if !statically_registered {
            state.registered_tools.clear();
        }
        if !bound {
            state.tool_bindings.clear();
        }
        state.mcp_imports.push(McpImport {
            url: "https://upstream.example/mcp".into(),
            auth: None,
            security_scheme: None,
            prefix: None,
            include: None,
            exclude: None,
            version: None,
            initial_card: None,
            issued_initial_card: None,
        });
        let component = components
            .components
            .iter()
            .find(|component| component.revision == harness.component_revision)
            .unwrap()
            .clone();
        let registry = Arc::new(TestRegistry::new(
            components.components.clone(),
            Some(component),
        ));
        harness.set_tool_deployment(state.clone());
        *registry.deployed_tools.lock().unwrap() = Some(state);
        harness.worker_service.component_service = Arc::new(RemoteComponentService::new(
            registry.clone(),
            &ComponentServiceConfig::default(),
        ));
        (harness, registry)
    }

    #[test]
    async fn describe_tool_keeps_static_precedence_over_mcp_imports() {
        for bound in [true, false] {
            let (harness, registry) = mcp_description_harness(true, bound).await;
            let result = harness
                .worker_service
                .describe_tool_rest(
                    harness.environment_id,
                    NativeToolDescribeRequest {
                        agent_id: None,
                        tool_name: "weather".into(),
                    },
                    scoped_invocation_auth(),
                    Surface::Rest,
                )
                .await;
            assert_eq!(
                result.unwrap().definition.commands.nodes[0].doc.summary,
                "declaration middleware"
            );
            assert!(registry.mcp_requests().is_empty());
        }
    }

    #[test]
    async fn describe_tool_discovers_with_caller_authority_and_preserves_typed_failures() {
        use golem_common::model::mcp_import::McpImportSource;
        use golem_mcp_import::tool::{Limits, ProjectedTool};
        use golem_service_base::model::mcp_import::McpImportObservation;

        for failure in [
            None,
            Some(RegistryServiceError::Unauthorized(
                "inspection denied".into(),
            )),
            Some(RegistryServiceError::NotFound("import missing".into())),
            Some(RegistryServiceError::BadRequest(vec![
                "invalid import".into(),
            ])),
            Some(RegistryServiceError::InternalServerError(
                "discovery unavailable".into(),
            )),
        ] {
            let (harness, registry) = mcp_description_harness(false, false).await;
            let source = McpImportSource {
                environment_id: harness.environment_id,
                deployment_revision: DeploymentRevision::INITIAL,
                import_index: 0,
                upstream_tool_name: String::new(),
            };
            let projection = ProjectedTool::new(
                &serde_json::json!({
                    "name": "upstream-weather",
                    "description": "projected weather",
                    "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
                }),
                "weather",
                Limits::default(),
            ).unwrap();
            registry.set_mcp_observation(Some(match &failure {
                Some(error) => Err(error.clone()),
                None => Ok(McpImportObservation {
                    source: source.clone(),
                    protocol_version: "2025-06-18".into(),
                    tools: vec![projection.clone()],
                    diagnostics: vec![],
                }),
            }));
            let auth = scoped_invocation_auth();
            let result = harness
                .worker_service
                .describe_tool_rest(
                    harness.environment_id,
                    NativeToolDescribeRequest {
                        agent_id: None,
                        tool_name: "weather".into(),
                    },
                    auth.clone(),
                    Surface::Rest,
                )
                .await;
            match failure {
                Some(expected) => match result {
                    Err(WorkerServiceError::RegistryServiceError(actual)) => {
                        assert_eq!(
                            std::mem::discriminant(&actual),
                            std::mem::discriminant(&expected)
                        );
                        assert_eq!(actual.to_string(), expected.to_string());
                    }
                    other => panic!("expected registry failure, got {other:?}"),
                },
                None => {
                    let described = result.unwrap();
                    assert_eq!(described.definition, projection.definition);
                    assert_eq!(described.deployment_revision, DeploymentRevision::INITIAL);
                }
            }
            assert_eq!(registry.mcp_requests(), vec![(source, auth, false)]);
            assert!(harness.worker_client.invocations.lock().unwrap().is_empty());
            assert!(
                harness
                    .worker_client
                    .invocation_session_starts
                    .lock()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    async fn mcp_description_checks_environment_before_discovery() {
        let (harness, registry) = mcp_description_harness(false, false).await;
        let auth =
            auth_ctx_with_permissions(vec![PermissionTarget::Agent(ClassPermissionTarget {
                owner: AgentOwnerPattern::AnyAgents,
                verb: None,
                resource: AgentResourcePattern::Any,
            })]);
        let result = harness
            .worker_service
            .describe_tool_rest(
                harness.environment_id,
                NativeToolDescribeRequest {
                    agent_id: None,
                    tool_name: "weather".into(),
                },
                auth,
                Surface::Rest,
            )
            .await;
        assert!(result.is_err());
        assert!(registry.mcp_requests().is_empty());
        assert!(harness.worker_client.invocations.lock().unwrap().is_empty());
        assert!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    async fn mcp_description_and_canonicalization_apply_declaration_middleware() {
        use golem_common::model::mcp_import::McpImportSource;
        use golem_common::model::tool::{
            ToolBindingInput, ToolFilesystemAccess, ToolProvisionConfig,
        };
        use golem_common::model::tool_middleware::{
            RegisteredToolMiddleware, ToolMiddlewareInstallation, ToolMiddlewareName,
            ToolMiddlewareSource,
        };
        use golem_common::schema::tool::{
            CommandIndex, Doc, MonomorphicToolMiddlewareScope, ToolMiddleware, ToolMiddlewareScope,
        };
        use golem_mcp_import::tool::{Limits, ProjectedTool};
        use golem_service_base::model::mcp_import::McpImportObservation;
        let (harness, registry) = mcp_description_harness(false, false).await;
        let projection = ProjectedTool::new(
            &serde_json::json!({
                "name": "upstream-weather",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
            }),
            "weather",
            Limits::default(),
        )
        .unwrap();
        let mut presented = projection.definition.clone();
        let mut child = presented.commands.nodes[0].clone();
        child.name = "execute".into();
        child.aliases = vec!["run".into()];
        presented.commands.nodes[0].body = None;
        presented.commands.nodes[0].subcommands = vec![CommandIndex(1)];
        presented.commands.nodes.push(child);
        let name = ToolMiddlewareName::try_from("project").unwrap();
        let middleware = RegisteredToolMiddleware {
            deployment_revision: DeploymentRevision::INITIAL,
            release_id: None,
            definition: ToolMiddleware {
                name: name.to_string(),
                version: "1.0.0".into(),
                aliases: vec![],
                doc: Doc::default(),
                parameter_schema: SchemaGraph::empty(),
                scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                    presented: presented.clone(),
                    expected: Some(projection.definition.clone()),
                })),
            },
            provision: ToolProvisionConfig::default(),
            source: ToolMiddlewareSource::Component {
                component_id: harness.component_id,
                component_revision: harness.component_revision,
                component_name: ComponentName("middleware:project".into()),
            },
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("middleware@example.com"),
            metadata_version: "0.1.0".into(),
            metadata_digest: Default::default(),
        };
        let installation = ToolMiddlewareInstallation {
            name: name.clone(),
            version: Some("1.0.0".into()),
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            account: Some(AccountEmail::new("middleware@example.com")),
            secret_keys_readable: None,
            secret_keys_revealable: None,
            filesystem_access: ToolFilesystemAccess::Denied,
        };
        {
            let mut deployed = registry.deployed_tools.lock().unwrap();
            let state = deployed.as_mut().unwrap();
            state.registered_tool_middlewares.insert(name, middleware);
            state
                .tool_middleware_configuration
                .environment_bindings
                .insert(
                    ToolName::try_from("weather").unwrap(),
                    ToolBindingInput {
                        middleware: Some(vec![installation]),
                        ..Default::default()
                    },
                );
        }
        registry.set_mcp_observation(Some(Ok(McpImportObservation {
            source: McpImportSource {
                environment_id: harness.environment_id,
                deployment_revision: DeploymentRevision::INITIAL,
                import_index: 0,
                upstream_tool_name: String::new(),
            },
            protocol_version: golem_common::model::mcp_import::PROTOCOL_VERSION.into(),
            tools: vec![projection.clone()],
            diagnostics: vec![],
        })));
        harness
            .worker_client
            .set_metadata_component_revision(ComponentRevision::INITIAL);
        let described = harness
            .worker_service
            .describe_tool_rest(
                harness.environment_id,
                NativeToolDescribeRequest {
                    agent_id: Some(harness.keyed_agent_id()),
                    tool_name: "weather".into(),
                },
                scoped_invocation_auth(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(described.definition, presented);
        let component = harness
            .worker_service
            .component_service
            .get_revision(harness.component_id, ComponentRevision::INITIAL)
            .await
            .unwrap();
        let agent = ToolBindingOwner::AgentType {
            agent_type_name: harness.agent_type_name.clone(),
        };
        let baseline = ToolBindingOwner::ComponentBaseline {
            component_id: harness.component_id,
        };
        let auth = scoped_invocation_auth();
        let service = &harness.worker_service;
        assert_eq!(
            service
                .canonical_tool_command_path(&component, &agent, "weather", &["run".into()], &auth,)
                .await
                .unwrap(),
            vec!["execute".to_string()]
        );
        assert!(
            service
                .canonical_tool_command_path(&component, &agent, "weather", &[], &auth,)
                .await
                .is_err()
        );
        assert!(
            service
                .canonical_tool_command_path(&component, &baseline, "weather", &[], &auth,)
                .await
                .is_err()
        );
        assert_eq!(
            service
                .canonical_tool_command_path(
                    &component,
                    &baseline,
                    "weather",
                    &["run".into()],
                    &auth,
                )
                .await
                .unwrap(),
            vec!["execute".to_string()]
        );
        assert!(harness.worker_client.invocations.lock().unwrap().is_empty());
        assert!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    async fn standalone_tool_trusted_keys_are_stable_and_provenance_separated() {
        let harness = RestHarness::new(AgentMode::Durable);
        let mut request = harness.tool_request();
        request.mode = NativeToolInvocationMode::Schedule;
        harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request,
                None,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let template = harness
            .worker_client
            .invocation_session_starts
            .lock()
            .unwrap()[0]
            .1
            .clone();
        let mut owners = Vec::new();
        for key in [
            InvocationRequestKey::Internal(IdempotencyKey::new("same".into())),
            InvocationRequestKey::RouteSession {
                scope: "route".into(),
                key: IdempotencyKey::new("same".into()),
            },
        ] {
            let mut attempts = Vec::new();
            for _ in 0..2 {
                let mut start = template.clone();
                start.request_key = Some(key.clone().into());
                let _ = harness
                    .worker_service
                    .invoke_agent_session(
                        start,
                        Box::pin(futures::stream::empty()),
                        true,
                        AuthCtx::system(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap();
                attempts.push(
                    harness
                        .worker_client
                        .invocation_session_starts
                        .lock()
                        .unwrap()
                        .last()
                        .unwrap()
                        .0,
                );
            }
            assert_eq!(attempts[0], attempts[1]);
            owners.push(attempts[0]);
        }
        assert_ne!(owners[0], owners[1]);
    }

    #[test]
    async fn tool_invocation_resolution_authorizes_before_disclosing_commands_or_names() {
        let harness = RestHarness::new(AgentMode::Durable);
        let denied = auth_ctx_with_permissions(vec![]);
        // A deployed command, an absent command of a deployed tool, and an absent tool answer
        // alike: each read names only what the request named.
        for (name, command) in [
            ("weather", "current"),
            ("weather", "absent"),
            ("absent", "current"),
        ] {
            let lookup = harness
                .worker_service
                .lookup_invocations(
                    harness.environment_id,
                    None,
                    &RestHarness::tool_key(),
                    None,
                    Some(&ToolName::try_from(name).unwrap()),
                    Some(command),
                    denied.clone(),
                    Surface::Rest,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&lookup, WorkerServiceError::InvocationNotFound(message)
                    if *message == format!("no invocation of {name} has this idempotency key")),
                "lookup of {name} {command}: {lookup:?}"
            );
            let id = golem_common::model::OwnedInvocationId::new(
                golem_common::model::InvocationOwner::Tool(ToolName::try_from(name).unwrap()),
                golem_common::model::InvocationId(uuid::Uuid::from_u128(123)),
            );
            let expected = format!("{name}.00000000-0000-0000-0000-00000000007b");
            let get = harness
                .worker_service
                .get_invocation(
                    harness.environment_id,
                    &id,
                    ClaimVisibility::Hidden,
                    denied.clone(),
                    Surface::Rest,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&get, WorkerServiceError::InvocationNotFound(message) if *message == expected),
                "get of {name}: {get:?}"
            );
            let cancel = harness
                .worker_service
                .cancel_invocation_by_id(harness.environment_id, &id, denied.clone(), Surface::Rest)
                .await
                .unwrap_err();
            assert!(
                matches!(&cancel, WorkerServiceError::InvocationNotFound(message) if *message == expected),
                "cancel of {name}: {cancel:?}"
            );
        }
    }

    #[test]
    async fn authorized_hosted_tool_invocation_does_not_require_guest_reachability() {
        let mut harness = RestHarness::new(AgentMode::Durable);
        let components = harness
            .worker_service
            .component_service
            .get_all_revisions(harness.component_id)
            .await
            .unwrap();
        let mut state = harness
            .worker_service
            .component_service
            .get_tool_deployment_state(
                harness.environment_id,
                harness.component_id,
                harness.component_revision,
            )
            .await
            .unwrap()
            .unwrap()
            .as_ref()
            .clone();
        state.tool_bindings.clear();
        harness.worker_service.component_service = Arc::new(StaticComponentService {
            components,
            tool_state: Some(state),
            tool_queries: Mutex::new(vec![]),
            revision_gate: Mutex::new(None),
        });
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut request = harness.tool_request();
        request.agent_id = Some(harness.keyed_agent_id());
        request.command_path = vec!["now".into()];
        request.mode = NativeToolInvocationMode::Schedule;
        harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request,
                Some(RestHarness::tool_key()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let starts = harness
            .worker_client
            .invocation_session_starts
            .lock()
            .unwrap();
        let tool = starts[0].1.external_tool.as_ref().unwrap();
        assert_eq!(tool.command_path, ["current"]);
        assert!(!tool.fresh_owner);
    }

    #[test]
    async fn native_tool_fresh_owner_uses_tool_identity_and_native_wire_shape() {
        let harness = RestHarness::new(AgentMode::Durable);
        let mut request = harness.tool_request();
        request.command_path = vec!["now".to_string()];
        let key = RestHarness::tool_key();
        harness
            .worker_client
            .set_invocation_output(AgentInvocationOutput {
                result: golem_common::model::AgentInvocationResult::ExternalTool {
                    result: Ok(
                        golem_common::model::tool::SerializableToolInvocationResult {
                            result: Some(Box::new(empty_constructor_parameters())),
                        },
                    ),
                },
                consumed_fuel: None,
                invocation_status: None,
                component_revision: Some(harness.component_revision),
                agent_id: None,
                idempotency_key: None,
                oplog_index: Some(OplogIndex::from_u64(7)),
                agent_fingerprint: Some(harness.worker_client.fingerprint),
                background_failure: None,
            });

        let response = harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request,
                Some(key.clone()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let starts = harness
            .worker_client
            .invocation_session_starts
            .lock()
            .unwrap();
        let (target, start) = &starts[0];
        let prepared = InvocationRequestKey::try_from(start.request_key.clone().unwrap()).unwrap();
        let InvocationRequestKey::Unkeyed(uuid) = prepared else {
            panic!("system requests are unkeyed")
        };
        assert_eq!(
            start.idempotency_key,
            Some(IdempotencyKey::new(uuid.to_string()).into())
        );
        assert_eq!(
            *target,
            AgentId::standalone_tool_invocation(
                harness.environment_id,
                TypeId::try_from(1u32).unwrap(),
                golem_common::model::InvocationId(uuid),
            )
        );
        assert_eq!(target.type_id(), Some(TypeId::try_from(1u32).unwrap()));
        assert_eq!(start.target_agent_id(), Some(&(*target).into()));
        assert_eq!(
            start
                .component_id
                .map(|id| ComponentId::try_from(id).unwrap()),
            None
        );
        assert!(start.constructor.is_none());
        assert!(start.method_name.is_none());
        assert!(start.input.is_none());
        assert!(start.expected_callee_fingerprint.is_none());
        let tool = start.external_tool.as_ref().unwrap();
        assert!(tool.fresh_owner);
        assert!(!tool.stdin && !tool.stdout);
        assert_eq!(tool.tool_name, "weather");
        assert_eq!(tool.command_path, ["current"]);
        assert!(matches!(
            response.result,
            Some(NativeToolResult::Success(_))
        ));
        assert_eq!(response.oplog_index, Some(OplogIndex::from_u64(7)));
    }

    #[test]
    async fn native_tool_existing_owner_requires_metadata_and_pins_fingerprint() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut request = harness.tool_request();
        let existing = harness.keyed_agent_id();
        request.agent_id = Some(existing);
        request.mode = NativeToolInvocationMode::Schedule;

        harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request,
                Some(IdempotencyKey::fresh()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let starts = harness
            .worker_client
            .invocation_session_starts
            .lock()
            .unwrap();
        let (target, start) = &starts[0];
        assert_eq!(target, &existing);
        assert_eq!(
            start.expected_callee_fingerprint.map(Uuid::from),
            Some(harness.worker_client.fingerprint.0)
        );
        assert_eq!(
            start.mode,
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32
        );
        assert!(!start.external_tool.as_ref().unwrap().fresh_owner);
    }

    #[test]
    async fn invocation_get_claims_require_permission_for_the_request_entry() {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationKind, InvocationLifecycleState,
        };
        use golem_common::model::authority::DesignatedKind;
        use golem_common::model::caller::{
            Claims, Pair, PrincipalRef, PublicCaller, TokenProvenance, UserPrincipal,
        };
        use golem_service_base::model::auth::denial::UnknownId;
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let agent_id = harness.keyed_agent_id();
        let id = golem_common::model::OwnedInvocationId::new(
            agent_id,
            golem_common::model::InvocationId(Uuid::from_u128(83)),
        );
        // A claims denial answers as the invocation that the request names, not as its agent.
        let unknown_invocation = UnknownId::new(DesignatedKind::Invocation, &id);
        *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
            id.id(),
            InvocationLifecycleState::Pending,
            InvocationKind::Method,
            Some("m".into()),
        ));
        let caller = Caller {
            original: Principal::User(UserPrincipal {
                pair: Pair::new("https://idp.example", "user-17"),
                claims: Claims::from_json(
                    r#"{"email":"private@example.com","groups":["support"]}"#.into(),
                )
                .unwrap(),
                authenticated_at: Timestamp::from(1000),
            }),
            immediate: Principal::Anonymous,
            tokens: vec![TokenProvenance {
                id: Uuid::from_u128(37),
                maker: Some(PrincipalRef::new(Pair::new(
                    "https://idp.example",
                    "maker-9",
                ))),
            }],
        };
        *harness.worker_client.invocation_caller.lock().unwrap() = Some(caller.clone());
        for oplog_index in [None, Some(5), Some(6), Some(7)] {
            let mut permissions = vec![agent_target(
                &agent_id,
                AgentVerb::View,
                AgentResourcePattern::Any,
            )];
            if let Some(index) = oplog_index {
                permissions.push(oplog_target(
                    &agent_id,
                    OplogResourcePattern::range(Some(index), Some(index)),
                ));
            }
            let auth = auth_ctx_with_permissions(permissions);
            let hidden = harness
                .worker_service
                .get_invocation(
                    harness.environment_id,
                    &id,
                    ClaimVisibility::Hidden,
                    auth.clone(),
                    Surface::Rest,
                )
                .await
                .unwrap();
            assert_eq!(
                hidden.caller,
                Some(PublicCaller::new(&caller, ClaimVisibility::Hidden))
            );
            let shown = harness
                .worker_service
                .get_invocation(
                    harness.environment_id,
                    &id,
                    ClaimVisibility::Shown,
                    auth,
                    Surface::Rest,
                )
                .await;
            if oplog_index == Some(6) {
                assert_eq!(
                    shown.unwrap().caller,
                    Some(PublicCaller::new(&caller, ClaimVisibility::Shown))
                );
            } else {
                assert!(
                    matches!(
                        &shown,
                        Err(WorkerServiceError::AgentAccessDenied { target, .. })
                            if *target == unknown_invocation
                    ),
                    "{shown:?}"
                );
            }
        }
        // The invocation starts between the reads: its request entry moves from 6 to 9.
        for (permitted, allowed) in [(vec![6, 9], true), (vec![6], false)] {
            *harness
                .worker_client
                .invocation_request_indexes
                .lock()
                .unwrap() = [6, 9].into();
            harness
                .worker_client
                .invocation_caller_reads
                .lock()
                .unwrap()
                .clear();
            let mut permissions = vec![agent_target(
                &agent_id,
                AgentVerb::View,
                AgentResourcePattern::Any,
            )];
            permissions.extend(permitted.into_iter().map(|index| {
                oplog_target(
                    &agent_id,
                    OplogResourcePattern::range(Some(index), Some(index)),
                )
            }));
            let shown = harness
                .worker_service
                .get_invocation(
                    harness.environment_id,
                    &id,
                    ClaimVisibility::Shown,
                    auth_ctx_with_permissions(permissions),
                    Surface::Rest,
                )
                .await;
            if allowed {
                assert_eq!(
                    shown.unwrap().caller,
                    Some(PublicCaller::new(&caller, ClaimVisibility::Shown))
                );
                assert_eq!(
                    *harness
                        .worker_client
                        .invocation_caller_reads
                        .lock()
                        .unwrap(),
                    vec![
                        InvocationCallerRead::Skip,
                        InvocationCallerRead::Shown { request_index: 6 },
                        InvocationCallerRead::Shown { request_index: 9 },
                    ]
                );
            } else {
                assert!(
                    matches!(
                        &shown,
                        Err(WorkerServiceError::AgentAccessDenied { target, .. })
                            if *target == unknown_invocation
                    ),
                    "{shown:?}"
                );
            }
        }
        *harness.worker_client.invocation_caller.lock().unwrap() = None;
        let unknown = harness
            .worker_service
            .get_invocation(
                harness.environment_id,
                &id,
                ClaimVisibility::Shown,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert!(
            serde_json::to_value(unknown)
                .unwrap()
                .get("caller")
                .is_none()
        );
    }

    #[test]
    async fn invocation_get_preserves_final_owner_and_key() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let final_owner = harness.keyed_agent_id();
        let final_key = IdempotencyKey::fresh();
        let id = golem_common::model::OwnedInvocationId::new(
            final_owner,
            final_key.value.parse().unwrap(),
        );
        *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
            id.id(),
            golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Pending,
            golem_api_grpc::proto::golem::workerexecutor::v1::InvocationKind::Tool,
            Some("tool:bash/run".into()),
        ));
        harness
            .worker_service
            .get_invocation(
                harness.environment_id,
                &id,
                ClaimVisibility::Hidden,
                AuthCtx::System,
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(
            *harness.worker_client.invocation_reads.lock().unwrap(),
            vec![(final_owner, id.id())]
        );
        assert!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec!["metadata"]
        );
    }

    #[test]
    async fn native_tool_rejects_an_untyped_existing_owner_before_dispatch() {
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut request = harness.tool_request();
        request.agent_id = Some(AgentId::from_parts(0, 1));

        let result = harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request,
                Some(RestHarness::tool_key()),
                AuthCtx::system(),
                Surface::Rest,
            )
            .await;
        assert!(
            matches!(
                result,
                Err(WorkerServiceError::GolemError(
                    WorkerExecutorError::NotAnAgent { .. }
                ))
            ),
            "{result:?}"
        );
        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec!["metadata"]
        );
        assert!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    async fn native_tool_denial_happens_before_metadata_or_dispatch() {
        let harness = RestHarness::new(AgentMode::Durable);
        let auth = AuthCtx::agent_with_effective_surface(
            AccountId(Uuid::new_v4()),
            AccountEmail::new("unauthorized-tool@golem"),
            EffectiveSurface {
                source_card_ids: vec![],
                lower: vec![],
                upper: vec![],
            },
        );

        assert!(
            harness
                .worker_service
                .invoke_tool_rest(
                    harness.environment_id,
                    harness.tool_request(),
                    Some(RestHarness::tool_key()),
                    auth,
                    Surface::Rest,
                )
                .await
                .is_err()
        );
        assert!(harness.worker_client.effects.lock().unwrap().is_empty());
        assert!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    async fn tool_addresses_are_not_agents_even_when_metadata_exists() {
        let harness = RestHarness::new(AgentMode::Durable);
        for agent_id in [AgentId::from_parts(0, 51), AgentId::from_parts(43, 52)] {
            let id = OwnedAgentId::new(harness.environment_id, &agent_id);
            assert!(matches!(
                harness
                    .worker_service
                    .get_metadata(&id, None, AuthCtx::system(), Surface::Rest)
                    .await,
                Err(WorkerServiceError::AgentNotFound(_))
            ));
            let update = harness
                .worker_service
                .update(
                    &id,
                    AgentUpdateMode::Automatic,
                    harness.component_revision,
                    false,
                    None,
                    None,
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await;
            let fork = harness
                .worker_service
                .fork_worker(
                    &id,
                    None,
                    OplogIndex::INITIAL,
                    None,
                    None,
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await;
            let revert = harness
                .worker_service
                .revert_worker(
                    &id,
                    RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                        last_oplog_index: OplogIndex::INITIAL,
                    }),
                    None,
                    AuthCtx::system(),
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await;
            for error in [update.unwrap_err(), fork.unwrap_err(), revert.unwrap_err()] {
                assert!(
                    matches!(error, WorkerServiceError::GolemError(WorkerExecutorError::NotAnAgent { agent_id: actual }) if actual == agent_id)
                );
            }
        }
        assert_eq!(
            *harness.worker_client.effects.lock().unwrap(),
            vec!["metadata"; 6]
        );
    }

    #[test]
    async fn standalone_tool_get_routes_without_an_index_and_keeps_the_public_id() {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationKind, InvocationLifecycleState,
        };
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let mut request = harness.tool_request();
        request.mode = NativeToolInvocationMode::Schedule;
        harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request,
                Some(RestHarness::tool_key()),
                scoped_invocation_auth(),
                Surface::Rest,
            )
            .await
            .unwrap();
        let (owner, _) = harness.worker_client.invocation_session_start();
        let unique = harness.worker_client.standalone_pins.lock().unwrap()[&owner].invocation_id;
        let id = golem_common::model::OwnedInvocationId::new(
            golem_common::model::InvocationOwner::Tool(ToolName::try_from("weather").unwrap()),
            unique,
        );
        *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
            unique,
            InvocationLifecycleState::Pending,
            InvocationKind::Tool,
            Some("tool:weather/current".into()),
        ));
        let got = harness
            .worker_service
            .get_invocation(
                harness.environment_id,
                &id,
                ClaimVisibility::Hidden,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(got.summary.invocation_id, id.to_string());
        assert_eq!(got.summary.agent_id, owner);
        assert_eq!(
            owner,
            AgentId::standalone_tool_invocation(
                harness.environment_id,
                owner.type_id().unwrap(),
                unique
            )
        );
        assert!(got.result.is_none());
    }

    fn invocation_summary_proto(
        invocation_id: golem_common::model::InvocationId,
        state: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState,
        kind: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationKind,
        operation: Option<String>,
    ) -> golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary {
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary {
            invocation_id: Some(invocation_id.0.into()),
            state: state as i32,
            kind: kind as i32,
            operation,
            changed_at: Some(::prost_types::Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            ..Default::default()
        }
    }

    /// A completed method result whose operation is not known cannot be decoded, so the read
    /// answers the summary with no result instead of failing.
    #[test]
    async fn a_completed_invocation_with_an_unknown_operation_keeps_its_summary() {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationKind as ProtoKind, InvocationLifecycleState as ProtoState,
        };
        let harness = RestHarness::new(AgentMode::Durable);
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let invocation_id = golem_common::model::InvocationId(Uuid::new_v4());
        let owned = golem_common::model::OwnedInvocationId::new(
            harness.some_agent_id().agent_id,
            invocation_id,
        );
        *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
            invocation_id,
            ProtoState::Completed,
            ProtoKind::Unspecified,
            None,
        ));
        harness
            .worker_client
            .set_invocation_output(AgentInvocationOutput {
                result: golem_common::model::AgentInvocationResult::AgentMethod {
                    output: SchemaValue::Tuple { elements: vec![] },
                },
                consumed_fuel: None,
                invocation_status: None,
                component_revision: Some(harness.component_revision),
                agent_id: None,
                idempotency_key: None,
                oplog_index: None,
                agent_fingerprint: None,
                background_failure: None,
            });

        let got = harness
            .worker_service
            .get_invocation(
                harness.environment_id,
                &owned,
                ClaimVisibility::Hidden,
                AuthCtx::system(),
                Surface::Rest,
            )
            .await;
        let got = got.unwrap_or_else(|error| {
            panic!("get of a completed invocation with unknown operation failed: {error}")
        });
        assert!(got.result.is_none());
    }

    /// A cancel that the executor accepts after the invocation's result reaches its settling
    /// background work, so it is a request, and the summary keeps the recorded result. A
    /// withdrawal leaves the invocation cancelled, with no code left to observe a request.
    #[test]
    async fn an_accepted_cancel_is_a_request_unless_it_withdrew_the_invocation() {
        use crate::api::invocation::InvocationState;
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationKind as ProtoKind, InvocationLifecycleState as ProtoState,
        };
        for (state, expected_state, requested) in [
            (ProtoState::Completed, InvocationState::Completed, true),
            (ProtoState::Cancelled, InvocationState::Cancelled, false),
        ] {
            let harness = RestHarness::new(AgentMode::Durable);
            harness
                .worker_client
                .set_metadata_component_revision(harness.component_revision);
            let invocation_id = golem_common::model::InvocationId(Uuid::new_v4());
            let owned = golem_common::model::OwnedInvocationId::new(
                harness.some_agent_id().agent_id,
                invocation_id,
            );
            *harness.worker_client.invocation_summary.lock().unwrap() = Some(
                invocation_summary_proto(invocation_id, state, ProtoKind::Method, None),
            );

            let cancellation = harness
                .worker_service
                .cancel_invocation_by_id(
                    harness.environment_id,
                    &owned,
                    AuthCtx::system(),
                    Surface::Rest,
                )
                .await
                .unwrap();

            assert_eq!(cancellation.summary.state, expected_state);
            assert_eq!(
                cancellation.requested, requested,
                "an accepted cancel of a {expected_state:?} invocation"
            );
        }
    }

    #[test]
    fn a_typeless_owner_keeps_the_1_6_check() {
        use golem_common::model::card::recipient::RecipientPattern;
        use golem_common::model::card::{AgentResourcePattern, parse_permission};

        let owner = golem_common::model::card::owner::AgentOwnerPattern::parse(&format!(
            "acme/shop/prod/cart/{}",
            golem_common::base_model::AgentId::from_parts(0, 9)
        ))
        .unwrap();
        let access = super::AgentAccess::agent(
            golem_common::model::authority::CatalogOperation::SimulateCrash,
            AgentVerb::SimulateCrash,
            AgentResourcePattern::Empty,
        );
        for grant in [
            "agent(acme/shop/prod/cart/*) @ acme : simulate-crash :",
            "agent(acme/shop/prod/cart/*) @ acme : view :",
            "agent(acme/shop/prod/billing/*) @ acme : simulate-crash :",
        ] {
            let surface = EffectiveSurface::from_grants(
                &[parse_permission(grant).unwrap()],
                &[],
                &[],
                &[],
                &RecipientPattern::parse("acme").unwrap(),
            )
            .unwrap();
            let auth = AuthCtx::agent_with_effective_surface(
                AccountId(uuid::Uuid::from_u128(1)),
                AccountEmail::new("acme@example.com".to_string()),
                surface,
            );
            let today = auth.authorize_permission(
                &super::AgentPermission::Agent(
                    AgentVerb::SimulateCrash,
                    AgentResourcePattern::Empty,
                )
                .target(owner.clone()),
            );
            let typeless = super::authorize_typeless_owner_with_1_6_check(&auth, &owner, &access);
            assert_eq!(typeless.is_ok(), today.is_ok(), "{grant}");
        }
    }

    /// The audit of the worker service's decisions.
    mod audit {
        use super::*;
        use crate::service::worker::test_audit::{TestAuditSink, audit_into};
        use golem_common::model::authority::CatalogOperation;
        use golem_service_base::model::auth::AuthorizationError;
        use golem_service_base::model::auth::audit::AuditOutcome;
        use test_r::test;

        /// An existing agent of the harness, and a caller whose cards allow reading its oplog
        /// from index 5 to 7.
        fn oplog_reader(harness: &RestHarness) -> (OwnedAgentId, AuthCtx) {
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let agent_id = harness.keyed_agent_id();
            let auth_ctx = auth_ctx_with_permissions(vec![oplog_target(
                &agent_id,
                OplogResourcePattern::range(Some(5), Some(7)),
            )]);
            (harness.owned(&agent_id), auth_ctx)
        }

        async fn read_oplog(
            harness: &RestHarness,
            owned: &OwnedAgentId,
            auth_ctx: AuthCtx,
        ) -> WorkerResult<GetOplogResponse> {
            read_oplog_of_incarnation(harness, owned, auth_ctx, None).await
        }

        /// Reads the oplog of the incarnation that `expected` names.
        async fn read_oplog_of_incarnation(
            harness: &RestHarness,
            owned: &OwnedAgentId,
            auth_ctx: AuthCtx,
            expected: Option<AgentFingerprint>,
        ) -> WorkerResult<GetOplogResponse> {
            harness
                .worker_service
                .get_oplog(
                    owned,
                    Some(OplogIndex::from_u64(5)),
                    None,
                    3,
                    expected,
                    None,
                    ClaimVisibility::Hidden,
                    auth_ctx,
                    Surface::Rest,
                )
                .await
        }

        fn read_the_oplog(harness: &RestHarness) -> bool {
            harness
                .worker_client
                .effects
                .lock()
                .unwrap()
                .contains(&"get-oplog")
        }

        fn is_audit_unavailable(error: &WorkerServiceError) -> bool {
            matches!(
                error,
                WorkerServiceError::AuthError(AuthServiceError::Unauthorized(
                    AuthorizationError::AuditUnavailable(_)
                ))
            )
        }

        #[test]
        async fn an_allowed_oplog_read_writes_its_record_with_its_surface() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());
            let (owned, auth_ctx) = oplog_reader(&harness);

            read_oplog(&harness, &owned, auth_ctx).await.unwrap();

            let records = sink.records();
            assert_eq!(records.len(), 1);
            assert_eq!(
                records[0].operation,
                CatalogOperation::ReadAgentOplog.name()
            );
            assert_eq!(records[0].surface, "rest");
            assert_eq!(records[0].outcome, AuditOutcome::Allowed);
            assert!(read_the_oplog(&harness));
        }

        #[test]
        async fn an_allowed_agent_log_read_reads_the_output_without_an_audit_record() {
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(TestAuditSink::failing());
            let (owned, _) = oplog_reader(&harness);
            let viewer = auth_ctx_with_permissions(vec![agent_target(
                &owned.agent_id,
                AgentVerb::View,
                AgentResourcePattern::Empty,
            )]);

            harness
                .worker_service
                .get_agent_log(&owned, None, 10, None, viewer, Surface::Rest)
                .await
                .unwrap();

            assert!(
                harness
                    .worker_client
                    .effects
                    .lock()
                    .unwrap()
                    .contains(&"agent-log")
            );
        }

        #[test]
        async fn a_file_read_and_listing_check_the_escaped_path_and_send_the_raw_path() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let agent_id = harness.keyed_agent_id();
            let owned = harness.owned(&agent_id);
            // A backslash separates paths on Windows, where a read refuses a name that holds one.
            let paths = [
                ("/logs/a\\*b.log", "/logs/a*b.log"),
                ("/logs/\\*", "/logs/*"),
                ("/logs/two\\nlines.log", "/logs/two\nlines.log"),
                ("/logs/control\\x7f", "/logs/control\u{7f}"),
            ]
            .into_iter()
            .chain(cfg!(not(windows)).then_some(("/logs/back\\\\slash", "/logs/back\\slash")))
            .collect::<Vec<_>>();
            // Each grant names one escaped path, so a wildcard never covers the read.
            let auth_ctx = auth_ctx_with_permissions(
                paths
                    .iter()
                    .flat_map(|(escaped, _)| {
                        [
                            FilesystemVerb::Stat,
                            FilesystemVerb::List,
                            FilesystemVerb::Read,
                        ]
                        .map(|verb| filesystem_target(&agent_id, verb, escaped))
                    })
                    .collect(),
            );

            for &(escaped, _) in &paths {
                let path = CanonicalFilePath::from_abs_str(escaped).unwrap();
                harness
                    .worker_service
                    .get_file_system_node(
                        &owned,
                        path.clone(),
                        FileReadMode::NewestSnapshot,
                        None,
                        auth_ctx.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap();
                let _contents = harness
                    .worker_service
                    .get_file_contents(
                        &owned,
                        path,
                        FileReadMode::NewestSnapshot,
                        None,
                        auth_ctx.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap();
            }

            assert_eq!(
                *harness.worker_client.file_paths.lock().unwrap(),
                paths
                    .iter()
                    .flat_map(|(_, raw)| [raw.to_string(), raw.to_string()])
                    .collect::<Vec<_>>()
            );
            let audited = sink
                .records()
                .iter()
                .flat_map(|record| record.parts.clone())
                .map(|part| match part.resource {
                    golem_service_base::model::auth::audit::AuditResource::Path { path } => path,
                    resource => panic!("{resource:?}"),
                })
                .collect::<HashSet<_>>();
            assert_eq!(
                audited,
                paths
                    .iter()
                    .map(|(escaped, _)| escaped.to_string())
                    .collect::<HashSet<_>>()
            );
        }

        #[test]
        async fn a_missing_listing_names_the_escaped_path() {
            let harness = RestHarness::new(AgentMode::Durable);
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            *harness.worker_client.file_listing_missing.lock().unwrap() = true;
            let agent_id = harness.keyed_agent_id();
            let owned = harness.owned(&agent_id);
            let auth_ctx = auth_ctx_with_permissions(
                [FilesystemVerb::Stat, FilesystemVerb::List]
                    .map(|verb| filesystem_target(&agent_id, verb, "/**"))
                    .to_vec(),
            );

            let result = harness
                .worker_service
                .get_file_system_node(
                    &owned,
                    CanonicalFilePath::from_abs_str("/logs/a\\nb").unwrap(),
                    FileReadMode::NewestSnapshot,
                    None,
                    auth_ctx,
                    Surface::Rest,
                )
                .await
                .unwrap_err();

            assert!(
                matches!(
                    &result,
                    WorkerServiceError::FileNotFound(path) if path.as_abs_str() == "/logs/a\\nb"
                ),
                "{result:?}"
            );
            assert_eq!(
                *harness.worker_client.file_paths.lock().unwrap(),
                vec!["/logs/a\nb".to_string()]
            );
        }

        #[test]
        async fn a_file_read_and_listing_of_a_path_that_no_name_escapes_to_are_invalid_targets() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let agent_id = harness.keyed_agent_id();
            let owned = harness.owned(&agent_id);
            let auth_ctx = auth_ctx_with_permissions(
                [
                    FilesystemVerb::Stat,
                    FilesystemVerb::List,
                    FilesystemVerb::Read,
                ]
                .map(|verb| filesystem_target(&agent_id, verb, "/**"))
                .to_vec(),
            );
            let invalid = |result: WorkerServiceError| {
                matches!(
                    result,
                    WorkerServiceError::FileRead(
                        golem_common::model::filesystem::FileReadError::InvalidTarget
                    )
                )
            };

            // A bare asterisk, an escape that escape_file_path does not give, a name that is not
            // UTF-8, and a raw path that a read refuses: one with a NUL, and on Windows one with a
            // backslash.
            for escaped in [
                "/logs/a*b.log",
                "/logs/*",
                "/logs/\\x41",
                "/logs/bad\\xff.log",
                "/logs/bad\\x00.log",
            ]
            .into_iter()
            .chain(cfg!(windows).then_some("/logs/back\\\\slash"))
            {
                let path = CanonicalFilePath::from_abs_str(escaped).unwrap();
                let listed = harness
                    .worker_service
                    .get_file_system_node(
                        &owned,
                        path.clone(),
                        FileReadMode::NewestSnapshot,
                        None,
                        auth_ctx.clone(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap_err();
                let read = harness
                    .worker_service
                    .get_file_contents(
                        &owned,
                        path,
                        FileReadMode::NewestSnapshot,
                        None,
                        auth_ctx.clone(),
                        Surface::Rest,
                    )
                    .await
                    .err()
                    .unwrap();
                assert!(invalid(listed), "{escaped}");
                assert!(invalid(read), "{escaped}");
            }
            assert!(harness.worker_client.file_paths.lock().unwrap().is_empty());
            assert!(sink.records().is_empty());
        }

        #[test]
        async fn an_oplog_read_whose_record_cannot_be_written_is_unavailable_and_reads_nothing() {
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(TestAuditSink::failing());
            let (owned, auth_ctx) = oplog_reader(&harness);

            let error = read_oplog(&harness, &owned, auth_ctx).await.unwrap_err();

            assert!(is_audit_unavailable(&error), "{error:?}");
            assert!(!read_the_oplog(&harness));
        }

        #[test]
        async fn a_denied_oplog_read_stays_denied_when_its_record_cannot_be_written() {
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(TestAuditSink::failing());
            let (owned, _) = oplog_reader(&harness);

            let error = read_oplog(&harness, &owned, auth_ctx_with_permissions(Vec::new()))
                .await
                .unwrap_err();

            assert!(
                matches!(error, WorkerServiceError::AgentAccessDenied { .. }),
                "{error:?}"
            );
            assert!(!read_the_oplog(&harness));
        }

        #[test]
        async fn a_simulated_crash_whose_record_cannot_be_written_is_unavailable_and_does_not_crash()
         {
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(TestAuditSink::failing());
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let agent_id = harness.keyed_agent_id();
            let auth_ctx = auth_ctx_with_permissions(vec![agent_target(
                &agent_id,
                AgentVerb::SimulateCrash,
                AgentResourcePattern::Empty,
            )]);

            let error = harness
                .worker_service
                .simulate_crash(
                    &harness.owned(&agent_id),
                    None,
                    auth_ctx,
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await
                .unwrap_err();

            assert!(is_audit_unavailable(&error), "{error:?}");
            assert!(
                !harness
                    .worker_client
                    .effects
                    .lock()
                    .unwrap()
                    .contains(&"simulate-crash")
            );
        }

        #[test]
        async fn a_simulated_crash_writes_one_record_of_its_own_operation() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let agent_id = harness.keyed_agent_id();
            let auth_ctx = auth_ctx_with_permissions(vec![agent_target(
                &agent_id,
                AgentVerb::SimulateCrash,
                AgentResourcePattern::Empty,
            )]);

            harness
                .worker_service
                .simulate_crash(
                    &harness.owned(&agent_id),
                    None,
                    auth_ctx,
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await
                .unwrap();

            let records = sink.records();
            assert_eq!(records.len(), 1, "{records:?}");
            assert_eq!(records[0].operation, CatalogOperation::SimulateCrash.name());
            assert_eq!(records[0].parts[0].verb, "simulate-crash");
            assert_eq!(records[0].outcome, AuditOutcome::Allowed);
        }

        /// May view every host agent.
        fn agent_viewer() -> AuthCtx {
            auth_ctx_with_permissions(vec![PermissionTarget::Agent(ClassPermissionTarget {
                owner: AgentOwnerPattern::AnyAgents,
                verb: Some(AgentVerb::View),
                resource: AgentResourcePattern::Any,
            })])
        }

        fn tool_viewer() -> AuthCtx {
            auth_ctx_with_permissions(vec![PermissionTarget::Tool(ClassPermissionTarget {
                owner: golem_common::model::card::owner::ToolOwnerPattern::AnyTools,
                verb: Some(golem_common::model::card::ToolVerb::View),
                resource: golem_common::model::card::ToolResourcePattern::AnyInvocation,
            })])
        }

        async fn describe_weather(
            harness: &RestHarness,
            agent_id: Option<AgentId>,
            component_id: Option<ComponentId>,
            auth: AuthCtx,
        ) -> WorkerResult<NativeToolDefinition> {
            describe_tool(harness, "weather", agent_id, component_id, auth).await
        }

        async fn describe_tool(
            harness: &RestHarness,
            tool_name: &str,
            agent_id: Option<AgentId>,
            _component_id: Option<ComponentId>,
            auth: AuthCtx,
        ) -> WorkerResult<NativeToolDefinition> {
            harness
                .worker_service
                .describe_tool_rest(
                    harness.environment_id,
                    NativeToolDescribeRequest {
                        agent_id,
                        tool_name: tool_name.into(),
                    },
                    auth,
                    Surface::Rest,
                )
                .await
        }

        #[test]
        async fn a_description_of_a_component_tool_writes_one_record_of_view_tool() {
            let sink = TestAuditSink::keeping();
            let (mut harness, _) = tool_description_harness().await;
            harness.worker_service.audit = audit_into(sink.clone());
            let component_id = Some(harness.component_id);

            describe_weather(&harness, None, component_id, tool_viewer())
                .await
                .unwrap();
            let denied = describe_weather(
                &harness,
                None,
                component_id,
                auth_ctx_with_permissions(Vec::new()),
            )
            .await
            .unwrap_err();

            // The denial keeps today's error.
            assert!(
                matches!(
                    denied,
                    WorkerServiceError::AuthError(AuthServiceError::Unauthorized(
                        AuthorizationError::PermissionNotAllowed(_)
                    ))
                ),
                "{denied:?}"
            );
            let records = sink.records();
            assert_eq!(records.len(), 2, "{records:?}");
            for record in &records {
                assert_eq!(record.operation, CatalogOperation::ViewTool.name());
                assert_eq!(record.parts.len(), 1);
                assert_eq!(record.parts[0].target.kind, "tool");
                assert_eq!(record.parts[0].target.id, "weather");
                assert_eq!(record.target_environment_id(), Some(harness.environment_id));
            }
            assert_eq!(records[0].outcome, AuditOutcome::Allowed);
            assert!(records[1].outcome != AuditOutcome::Allowed);
        }

        #[test]
        async fn a_description_of_a_component_tool_whose_record_cannot_be_written_describes_nothing()
         {
            let (mut harness, components) = tool_description_harness().await;
            harness.worker_service.audit = audit_into(TestAuditSink::failing());

            let error = describe_weather(&harness, None, Some(harness.component_id), tool_viewer())
                .await
                .unwrap_err();

            assert!(is_audit_unavailable(&error), "{error:?}");
            assert!(components.tool_queries.lock().unwrap().is_empty());
        }

        #[test]
        async fn a_description_of_a_hosted_tool_writes_one_record_of_view_hosted_tool() {
            let sink = TestAuditSink::keeping();
            let (mut harness, _) = tool_description_harness().await;
            harness.worker_service.audit = audit_into(sink.clone());
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let agent_id = harness.keyed_agent_id();

            describe_weather(&harness, Some(agent_id), None, agent_viewer())
                .await
                .unwrap();

            let records = sink.records();
            assert_eq!(records.len(), 1, "{records:?}");
            let record = &records[0];
            assert_eq!(record.operation, CatalogOperation::ViewHostedTool.name());
            assert_eq!(record.outcome, AuditOutcome::Allowed);
            let targets = record
                .parts
                .iter()
                .map(|part| (part.target.kind.as_str(), part.target.id.clone()))
                .collect::<Vec<_>>();
            assert_eq!(
                targets,
                [
                    ("agent", agent_id.as_uuid().to_string()),
                    ("tool", "weather".to_string())
                ]
            );
        }

        #[test]
        async fn a_description_of_a_malformed_tool_name_is_refused_before_any_check() {
            let sink = TestAuditSink::keeping();
            let (mut harness, components) = tool_description_harness().await;
            harness.worker_service.audit = audit_into(sink.clone());
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let agent_id = harness.keyed_agent_id();

            for (agent_id, component_id) in
                [(None, Some(harness.component_id)), (Some(agent_id), None)]
            {
                for auth in [agent_viewer(), auth_ctx_with_permissions(Vec::new())] {
                    let error = describe_tool(&harness, "Not_Kebab", agent_id, component_id, auth)
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(error, WorkerServiceError::TypeChecker(_)),
                        "{agent_id:?} {component_id:?}: {error:?}"
                    );
                }
            }

            let records = sink.records();
            assert!(records.is_empty(), "{records:?}");
            assert!(components.tool_queries.lock().unwrap().is_empty());
        }

        fn is_type_not_found(error: &WorkerServiceError) -> bool {
            matches!(
                error,
                WorkerServiceError::RegistryServiceError(RegistryServiceError::NotFound(_))
            )
        }

        #[test]
        async fn a_refused_type_lookup_is_not_found_and_writes_one_denial() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());

            let error = harness
                .worker_service
                .deployed_agent_type(
                    harness.environment_id,
                    &harness.agent_type_name,
                    &auth_ctx_with_permissions(Vec::new()),
                    Surface::Rest,
                )
                .await
                .unwrap_err();

            assert!(is_type_not_found(&error), "{error:?}");
            let records = sink.records();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
            assert_eq!(
                records[0].outcome,
                AuditOutcome::Forbidden {
                    missing_grant: None
                }
            );
            assert_eq!(records[0].surface, "rest");
            assert_eq!(
                records[0].target_environment_id(),
                Some(harness.environment_id)
            );
        }

        #[test]
        async fn a_refused_type_lookup_is_not_found_also_when_the_sink_fails() {
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(TestAuditSink::failing());

            let error = harness
                .worker_service
                .deployed_agent_type(
                    harness.environment_id,
                    &harness.agent_type_name,
                    &auth_ctx_with_permissions(Vec::new()),
                    Surface::Rest,
                )
                .await
                .unwrap_err();

            assert!(is_type_not_found(&error), "{error:?}");
        }

        /// May view every environment, so a missing agent reaches its decision.
        fn environment_viewer() -> PermissionTarget {
            use golem_common::model::card::owner::EnvironmentOwnerPattern;
            use golem_common::model::card::{EnvironmentResourcePattern, EnvironmentVerb};
            PermissionTarget::Environment(ClassPermissionTarget {
                owner: EnvironmentOwnerPattern::AnyEnvironments,
                verb: Some(EnvironmentVerb::View),
                resource: EnvironmentResourcePattern::Any,
            })
        }

        #[test]
        async fn an_authorized_read_of_a_missing_agent_is_not_found_and_writes_no_record() {
            for sink in [TestAuditSink::keeping(), TestAuditSink::failing()] {
                let mut harness = RestHarness::new(AgentMode::Durable);
                harness.worker_service.audit = audit_into(sink.clone());
                // No metadata: the keyed agent does not exist.
                let agent_id = harness.keyed_agent_id();
                let auth_ctx = auth_ctx_with_permissions(vec![
                    environment_viewer(),
                    oplog_target(&agent_id, OplogResourcePattern::range(Some(5), Some(7))),
                ]);

                let error = read_oplog(&harness, &harness.owned(&agent_id), auth_ctx)
                    .await
                    .unwrap_err();

                assert!(
                    matches!(error, WorkerServiceError::AgentNotFound(_)),
                    "{error:?}"
                );
                assert!(sink.records().is_empty());
            }

            // The agent exists, but the request names another incarnation: not found and no
            // record, as for a missing agent, also when the record could not be written.
            for sink in [TestAuditSink::keeping(), TestAuditSink::failing()] {
                let mut harness = RestHarness::new(AgentMode::Durable);
                harness.worker_service.audit = audit_into(sink.clone());
                let (owned, auth_ctx) = oplog_reader(&harness);

                let error = read_oplog_of_incarnation(
                    &harness,
                    &owned,
                    auth_ctx,
                    Some(AgentFingerprint::new()),
                )
                .await
                .unwrap_err();

                assert!(
                    matches!(error, WorkerServiceError::AgentNotFound(_)),
                    "{error:?}"
                );
                assert!(sink.records().is_empty());
                assert!(!read_the_oplog(&harness));
            }
        }

        #[test]
        async fn an_unauthorized_read_of_another_incarnation_writes_one_denial() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());
            let (owned, _) = oplog_reader(&harness);

            let error = read_oplog_of_incarnation(
                &harness,
                &owned,
                auth_ctx_with_permissions(Vec::new()),
                Some(AgentFingerprint::new()),
            )
            .await
            .unwrap_err();

            assert!(
                matches!(error, WorkerServiceError::AgentAccessDenied { .. }),
                "{error:?}"
            );
            let records = sink.records();
            assert_eq!(records.len(), 1);
            assert!(records[0].outcome != AuditOutcome::Allowed);
            assert!(!read_the_oplog(&harness));
        }

        #[test]
        async fn an_unauthorized_read_of_a_missing_agent_writes_one_denial() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());
            let agent_id = harness.keyed_agent_id();

            let error = read_oplog(
                &harness,
                &harness.owned(&agent_id),
                auth_ctx_with_permissions(vec![environment_viewer()]),
            )
            .await
            .unwrap_err();

            assert!(
                matches!(error, WorkerServiceError::AgentAccessDenied { .. }),
                "{error:?}"
            );
            let records = sink.records();
            assert_eq!(records.len(), 1);
            assert!(records[0].outcome != AuditOutcome::Allowed);
        }

        #[test]
        async fn a_listing_of_agents_writes_one_record_with_its_surface() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());

            harness
                .worker_service
                .find_metadata(
                    harness.environment_id,
                    &harness.agent_type_name,
                    None,
                    None,
                    ScanCursor::default(),
                    10,
                    false,
                    None,
                    scoped_invocation_auth(),
                    Surface::Rest,
                )
                .await
                .unwrap();

            let records = sink.records();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
            assert_eq!(records[0].surface, "rest");
            assert_eq!(records[0].outcome, AuditOutcome::Allowed);
        }

        #[test]
        async fn a_listing_whose_record_cannot_be_written_fails_as_audit_unavailable() {
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(TestAuditSink::failing());

            let error = harness
                .worker_service
                .find_metadata(
                    harness.environment_id,
                    &harness.agent_type_name,
                    None,
                    None,
                    ScanCursor::default(),
                    10,
                    false,
                    None,
                    scoped_invocation_auth(),
                    Surface::Rest,
                )
                .await
                .unwrap_err();

            assert!(is_audit_unavailable(&error), "{error:?}");
        }

        #[test]
        async fn a_lookup_of_an_agent_type_before_an_invocation_writes_no_listing_record() {
            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());

            let _ = harness
                .worker_service
                .deployed_agent_type(
                    harness.environment_id,
                    &harness.agent_type_name,
                    &scoped_invocation_auth(),
                    Surface::Rest,
                )
                .await
                .unwrap();

            assert!(sink.records().is_empty());
        }

        /// The agent that calls the worker service through the executor, as a request names it.
        fn calling_agent() -> Caller {
            use golem_common::model::caller::{AgentPrincipal, Principal};
            Caller::entry(Principal::Agent(AgentPrincipal {
                issuer: "golem".to_string(),
                agent_id: Uuid::from_u128(0xa1),
                address: AgentId::from_parts(0, 10),
                fingerprint: AgentFingerprint(Uuid::from_u128(0xf2)),
                agent_type: AgentTypeName("Caller".to_string()),
                environment_id: EnvironmentId(Uuid::from_u128(1)),
            }))
        }

        #[test]
        async fn a_fork_or_an_update_for_a_named_calling_agent_is_recorded_for_that_agent() {
            use golem_service_base::model::auth::audit::AuditPrincipal;

            let caller = calling_agent();
            let agent = AuditPrincipal::from(&caller.immediate);
            for (operation, verb) in [
                (CatalogOperation::ForkAgent, AgentVerb::Fork),
                (
                    CatalogOperation::UpdateAgentRevision,
                    AgentVerb::UpdateRevision,
                ),
            ] {
                let sink = TestAuditSink::keeping();
                let mut harness = RestHarness::new(AgentMode::Durable);
                harness.worker_service.audit = audit_into(sink.clone());
                harness
                    .worker_client
                    .set_metadata_component_revision(ComponentRevision::INITIAL);
                let agent_id = harness.keyed_agent_id();
                let owned = harness.owned(&agent_id);
                let auth_ctx = auth_ctx_with_permissions(vec![agent_target(
                    &agent_id,
                    verb,
                    AgentResourcePattern::Empty,
                )]);

                // The record is written when the call is decided, before the executor is asked,
                // so the answer of the executor double does not matter here.
                if operation == CatalogOperation::ForkAgent {
                    let _ = harness
                        .worker_service
                        .fork_worker(
                            &owned,
                            None,
                            OplogIndex::from_u64(1),
                            Some(caller.clone()),
                            None,
                            auth_ctx,
                            Surface::Internal,
                        )
                        .await;
                } else {
                    let _ = harness
                        .worker_service
                        .update(
                            &owned,
                            AgentUpdateMode::Automatic,
                            ComponentRevision::INITIAL,
                            false,
                            None,
                            Some(caller.clone()),
                            auth_ctx,
                            Surface::Internal,
                        )
                        .await;
                }

                let records = sink.records();
                let record = records
                    .iter()
                    .find(|record| record.operation == operation.name())
                    .unwrap_or_else(|| panic!("no {operation} record in {records:?}"));
                assert_eq!(record.outcome, AuditOutcome::Allowed, "{operation}");
                assert_eq!(record.surface, "internal", "{operation}");
                assert_eq!(record.caller.original, agent, "{operation}");
                assert_eq!(record.caller.immediate, agent, "{operation}");
                assert_eq!(record.principal, agent, "{operation}");
            }
        }

        #[test]
        async fn an_impersonated_read_is_recorded_for_the_admin_on_the_target_accounts_authority() {
            use golem_common::model::caller::{AccountAuthentication, AccountPrincipal, Principal};
            use golem_common::model::plan::PlanId;
            use golem_service_base::model::auth::audit::AuditPrincipal;

            let sink = TestAuditSink::keeping();
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink.clone());
            let (owned, _) = oplog_reader(&harness);
            let admin = AccountId(Uuid::from_u128(0xad));
            let target = AccountId(Uuid::from_u128(0x7a));
            // The admin acts on the target account, whose cards allow the read.
            let auth_ctx = AuthCtx::admin_impersonation(
                admin,
                target,
                AccountEmail::new("target@golem"),
                BTreeSet::new(),
                PlanId(Uuid::from_u128(0x91)),
                EffectiveSurface {
                    source_card_ids: Vec::new(),
                    lower: vec![GrantSurface {
                        positive: vec![oplog_target(
                            &owned.agent_id,
                            OplogResourcePattern::range(Some(5), Some(7)),
                        )],
                        negative: Vec::new(),
                    }],
                    upper: Vec::new(),
                },
            );

            read_oplog(&harness, &owned, auth_ctx).await.unwrap();

            let account = |account_id| {
                AuditPrincipal::from(&Principal::Account(AccountPrincipal {
                    issuer: harness.worker_service.golem_issuer.to_string(),
                    account_id,
                    authentication: AccountAuthentication::ApiToken,
                }))
            };
            let records = sink.records();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].outcome, AuditOutcome::Allowed);
            assert_eq!(records[0].caller.original, account(admin));
            assert_eq!(records[0].caller.immediate, account(admin));
            assert_eq!(records[0].principal, account(target));
        }

        /// The other registration of the harness's agent type: an older component that
        /// implements it, which the caller may not see.
        fn older_type_id() -> TypeId {
            TypeId::try_from(43u32).unwrap()
        }

        /// A harness whose agent type also has `older_type_id`'s registration, and a caller that
        /// may see the harness's own component and invoke its keyed agent.
        async fn harness_with_a_hidden_older_registration(
            sink: Arc<TestAuditSink>,
        ) -> (RestHarness, AuthCtx) {
            let mut harness = RestHarness::new(AgentMode::Durable);
            harness.worker_service.audit = audit_into(sink);
            harness
                .worker_client
                .set_metadata_component_revision(ComponentRevision::INITIAL);
            let current = harness
                .worker_service
                .component_service
                .get_revision(harness.component_id, harness.component_revision)
                .await
                .unwrap();
            let mut older = current.clone();
            older.id = ComponentId(Uuid::from_u128(0x01d));
            older.component_name = ComponentName("older-weather-component".to_string());
            harness.worker_service.component_service = Arc::new(StaticComponentService {
                components: vec![current.clone(), older.clone()],
                tool_state: None,
                tool_queries: Mutex::new(vec![]),
                revision_gate: Mutex::new(None),
            });
            let registered = |component: &Component, type_id| RegisteredAgentType {
                type_id,
                agent_type: current.metadata.agent_types()[0].clone(),
                implemented_by: RegisteredAgentTypeImplementer {
                    component_id: component.id,
                    component_revision: component.revision,
                    component_name: component.component_name.0.clone(),
                    account_id: component.account_id,
                    account_email: component.account_email.clone(),
                },
            };
            harness.worker_service.agent_types =
                agent_type_resolver(Arc::new(TestRegistryService {
                    removed: false,
                    older: vec![registered(&older, older_type_id())],
                    provisional_tool_state: None,
                    resolved: ResolvedAgentType {
                        registered_agent_type: registered(&current, harness.type_id),
                        environment_id: harness.environment_id,
                        deployment_revision: DeploymentRevision::INITIAL,
                        current_deployment_revision: Some(CurrentDeploymentRevision::INITIAL),
                    },
                }));
            let auth = auth_ctx_with_permissions(vec![
                super::super::agent_type_check(&current, &harness.agent_type_name),
                agent_target(
                    &harness.keyed_agent_id(),
                    AgentVerb::Invoke,
                    AgentResourcePattern::Any,
                ),
            ]);
            (harness, auth)
        }

        #[test]
        async fn a_listing_of_a_type_with_two_registrations_writes_one_record() {
            let sink = TestAuditSink::keeping();
            let (harness, sees_current) =
                harness_with_a_hidden_older_registration(sink.clone()).await;
            let older = harness
                .worker_service
                .component_service
                .get_revision(
                    ComponentId(Uuid::from_u128(0x01d)),
                    harness.component_revision,
                )
                .await
                .unwrap();
            let current = harness
                .worker_service
                .component_service
                .get_revision(harness.component_id, harness.component_revision)
                .await
                .unwrap();
            // One card for each registration, so that the record names the cards that allow it.
            let (card_of_current, card_of_older) = (CardId::new(), CardId::new());
            let with_cards = |cards: Vec<(CardId, PermissionTarget)>| {
                let (source_card_ids, lower) = cards
                    .into_iter()
                    .map(|(card_id, check)| {
                        (
                            card_id,
                            GrantSurface {
                                positive: vec![check],
                                negative: Vec::new(),
                            },
                        )
                    })
                    .unzip();
                AuthCtx::agent_with_effective_surface(
                    AccountId::new(),
                    AccountEmail::new("caller@golem"),
                    EffectiveSurface {
                        source_card_ids,
                        lower,
                        upper: Vec::new(),
                    },
                )
            };
            let current_check = super::super::agent_type_check(&current, &harness.agent_type_name);
            let older_check = super::super::agent_type_check(&older, &harness.agent_type_name);
            let sees_older = with_cards(vec![(card_of_older, older_check.clone())]);
            let sees_both = with_cards(vec![
                (card_of_current, current_check),
                (card_of_older, older_check),
            ]);
            let sees_none = auth_ctx_with_permissions(Vec::new());

            for (caller, auth, allowed, grantors) in [
                (
                    "a caller that sees the current registration",
                    sees_current,
                    true,
                    vec![],
                ),
                (
                    "a caller that sees the older registration",
                    sees_older,
                    true,
                    vec![card_of_older],
                ),
                (
                    "a caller that sees both registrations",
                    sees_both,
                    true,
                    vec![card_of_current, card_of_older],
                ),
                (
                    "a caller that sees no registration",
                    sees_none,
                    false,
                    vec![],
                ),
            ] {
                let before = sink.records().len();
                let listed = harness
                    .worker_service
                    .find_metadata(
                        harness.environment_id,
                        &harness.agent_type_name,
                        None,
                        None,
                        ScanCursor::default(),
                        10,
                        false,
                        None,
                        auth,
                        Surface::Rest,
                    )
                    .await;

                assert_eq!(listed.is_ok(), allowed, "{caller}: {listed:?}");
                let records = sink.records().split_off(before);
                assert_eq!(records.len(), 1, "{caller}: {records:?}");
                assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
                assert_eq!(
                    records[0].outcome == AuditOutcome::Allowed,
                    allowed,
                    "{caller}: {records:?}"
                );
                // The record names every card that allows a registration that the listing
                // scans.
                let named = records[0]
                    .grantors
                    .iter()
                    .map(|grantor| grantor.card_id)
                    .collect::<BTreeSet<_>>();
                assert_eq!(
                    named,
                    grantors.into_iter().collect::<BTreeSet<_>>(),
                    "{caller}"
                );
            }
        }

        #[test]
        async fn an_invoke_by_agent_id_writes_no_denial_for_another_registration_of_its_type() {
            let sink = TestAuditSink::keeping();
            let (harness, auth) = harness_with_a_hidden_older_registration(sink.clone()).await;
            let mut request = harness.invoke_request();
            request.agent_id = Some(harness.keyed_agent_id());
            request.parameters = None;

            harness.invoke_rest(request, None, auth).await.unwrap();

            let records = sink.records();
            assert!(
                records
                    .iter()
                    .all(|record| record.operation != CatalogOperation::ListAgents.name()),
                "{records:?}"
            );
        }

        #[test]
        async fn an_invoke_by_agent_id_of_a_hidden_registration_is_not_found_and_writes_one_denial()
        {
            let sink = TestAuditSink::keeping();
            let (harness, auth) = harness_with_a_hidden_older_registration(sink.clone()).await;
            // An agent of the older registration's type, which the caller may not see.
            let agent_id = AgentId::keyed(
                harness.environment_id,
                older_type_id(),
                &harness.agent_key(),
            );
            let mut request = harness.invoke_request();
            request.agent_id = Some(agent_id);
            request.parameters = None;

            let error = harness.invoke_rest(request, None, auth).await.unwrap_err();

            assert!(
                matches!(error, WorkerServiceError::AgentNotFound(id) if id == agent_id),
                "{error:?}"
            );
            let records = sink.records();
            assert_eq!(records.len(), 1, "{records:?}");
            assert_eq!(records[0].operation, CatalogOperation::ListAgents.name());
            assert_ne!(records[0].outcome, AuditOutcome::Allowed);
        }
    }

    /// Each access that a call site of this service decides, named by its call sites. A call
    /// site that builds a new access adds it here.
    fn call_site_accesses() -> Vec<(&'static str, super::AgentAccess)> {
        use super::{AgentAccess, AgentPermission, session_start_access, tool_access};
        use golem_api_grpc::proto::golem::worker::{
            AgentInvocationMode, ExternalToolInvocation, IdempotencyKey, InvocationStart,
        };
        use golem_common::model::InvocationId;
        use golem_common::model::authority::{CatalogOperation as Op, Resource};
        use golem_common::model::card::AgentResourcePattern as R;

        let lookup = AgentInvocationMode::Lookup as i32;
        let call = AgentInvocationMode::Await as i32;
        let method = "increment".to_string();
        let invocation = Uuid::from_u128(0x11);
        let key = invocation.to_string();
        let path = CanonicalFilePath::from_abs_str("/data/a.txt").unwrap();
        let file_path = Resource::Path(path.as_abs_str().to_string());
        let file = |verb| AgentPermission::filesystem(verb, &path).unwrap();
        let promise_id = golem_common::model::PromiseId {
            agent_id: AgentId::from_parts(0, 9),
            fingerprint: AgentFingerprint(Uuid::from_u128(0xf1)),
            oplog_idx: OplogIndex::from_u64(3),
        };
        let agent = |operation, verb, resource| AgentAccess::agent(operation, verb, resource);
        let tool_start = |mode, idempotency_key| InvocationStart {
            mode,
            idempotency_key,
            external_tool: Some(ExternalToolInvocation {
                tool_name: "bash".to_string(),
                command_path: vec!["ls".to_string()],
                fresh_owner: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        vec![
            ("create, launch", AgentAccess::create_agent(R::Any)),
            ("upsert", AgentAccess::upsert_agent()),
            (
                "lookup of a method",
                AgentAccess::invocation(lookup, Some(&method), Some(&key)),
            ),
            (
                "lookup without a method",
                AgentAccess::invocation(lookup, None, Some(&key)),
            ),
            (
                "lookup with a key that is not an invocation ID",
                AgentAccess::invocation(lookup, None, Some("not-an-invocation-id")),
            ),
            (
                "invocation of a method",
                AgentAccess::invocation(call, Some(&method), None),
            ),
            (
                "start without a method",
                AgentAccess::invocation(call, None, None),
            ),
            ("invoke, session resume", AgentAccess::invoke(&method)),
            (
                "connect, metadata, wallet, REST lookup",
                agent(Op::ViewAgent, AgentVerb::View, R::Empty),
            ),
            (
                "describe a tool of an agent",
                AgentAccess::hosted_tool(ToolName::try_from("weather").unwrap()),
            ),
            (
                "delete",
                agent(Op::DeleteAgent, AgentVerb::Delete, R::Empty),
            ),
            (
                "simulate a crash",
                agent(Op::SimulateCrash, AgentVerb::SimulateCrash, R::Empty),
            ),
            (
                "resume",
                agent(Op::ResumeAgent, AgentVerb::Resume, R::Empty),
            ),
            ("update the revision", AgentAccess::update_revision(None)),
            ("fork", AgentAccess::fork(None)),
            ("revert", agent(Op::RevertAgent, AgentVerb::Revert, R::Any)),
            (
                "revert to an oplog index",
                agent(Op::RevertAgent, AgentVerb::Revert, R::OplogIndex(5)),
            ),
            (
                "activate a plugin",
                agent(Op::ActivateProcessor, AgentVerb::ActivatePlugin, R::Any),
            ),
            (
                "deactivate a plugin",
                agent(Op::DeactivateProcessor, AgentVerb::DeactivatePlugin, R::Any),
            ),
            (
                "complete a promise",
                AgentAccess::promise(
                    promise_id,
                    AgentPermission::Agent(AgentVerb::Invoke, R::Any),
                ),
            ),
            (
                "read the oplog, read one oplog entry",
                AgentAccess::new(
                    Op::ReadAgentOplog,
                    Resource::None,
                    [AgentPermission::Oplog(OplogResourcePattern::range(
                        Some(1),
                        Some(10),
                    ))],
                ),
            ),
            (
                "search the oplog",
                AgentAccess::new(
                    Op::ReadAgentOplog,
                    Resource::None,
                    [AgentPermission::Oplog(OplogResourcePattern::Any)],
                ),
            ),
            (
                "list files",
                AgentAccess::new(
                    Op::ListFiles,
                    file_path.clone(),
                    [file(FilesystemVerb::Stat), file(FilesystemVerb::List)],
                ),
            ),
            (
                "read a file",
                AgentAccess::new(Op::ReadFile, file_path, [file(FilesystemVerb::Read)]),
            ),
            (
                "read an invocation",
                AgentAccess::on_invocation(
                    Op::ReadInvocation,
                    InvocationId(invocation),
                    AgentPermission::Agent(AgentVerb::View, R::Any),
                ),
            ),
            (
                "list invocations",
                AgentAccess::new(
                    Op::ListInvocations,
                    Resource::None,
                    [AgentPermission::Agent(AgentVerb::View, R::Any)],
                ),
            ),
            (
                "cancel an invocation",
                AgentAccess::on_invocation(
                    Op::CancelInvocation,
                    InvocationId(invocation),
                    AgentPermission::Agent(
                        AgentVerb::CancelInvocation,
                        R::InvocationId(AgentInvocationIdPattern::Uuid(invocation)),
                    ),
                ),
            ),
            (
                "tool lookup on an agent",
                tool_access(true, Some(&key), AgentVerb::View, "bash", &[]),
            ),
            (
                "tool call on an agent",
                tool_access(false, None, AgentVerb::Invoke, "bash", &["ls".to_string()]),
            ),
            (
                "gRPC tool lookup on an agent",
                session_start_access(&tool_start(
                    lookup,
                    Some(IdempotencyKey { value: key.clone() }),
                )),
            ),
            (
                "gRPC tool start on an agent",
                session_start_access(&tool_start(call, None)),
            ),
        ]
    }

    /// Asserts that each part of `operation` has checks, and that each check is a check of its
    /// part. A part without a check, or with a check of another part, would deny every caller of
    /// its call site. Only the tool part of a hosted exec is not checked today.
    fn assert_checks_belong_to_parts(
        site: &str,
        operation: &golem_common::model::authority::Operation,
        checks: &[PartChecks],
    ) {
        use golem_common::model::authority::{CatalogOperation, ToolVerb, Verb};

        let parts = operation.parts();
        assert_eq!(parts.len(), checks.len(), "{site}");
        for (part, part_checks) in parts.iter().zip(checks) {
            let PartChecks::Checks(part_checks) = part_checks else {
                assert!(
                    matches!(
                        (operation.name(), part.verb),
                        (CatalogOperation::HostedExec, Verb::Tool(ToolVerb::Invoke))
                            | (CatalogOperation::ViewHostedTool, Verb::Tool(ToolVerb::View))
                    ),
                    "{site}: only the tool part of a hosted exec or a hosted tool's description \
                     is not checked today"
                );
                continue;
            };
            assert!(!part_checks.is_empty(), "{site}: a part without a check");
            for check in part_checks {
                assert!(
                    golem_common::model::card::check_belongs_to_part(part.verb, check),
                    "{site}: {check:?} is not a check of {:?}",
                    part.verb
                );
            }
        }
    }

    #[test]
    async fn scalar_receipts_roundtrip_to_the_same_invocation() {
        use golem_common::model::{InvocationOwner, OwnedInvocationId};
        for owner_kind in ["component", "hosted", "host"] {
            for scheduled in [false, true] {
                let mut harness = RestHarness::new(AgentMode::Durable);
                harness
                    .worker_client
                    .set_metadata_component_revision(harness.component_revision);
                if owner_kind == "host" {
                    let components = harness
                        .worker_service
                        .component_service
                        .get_all_revisions(harness.component_id)
                        .await
                        .unwrap();
                    let mut state = harness
                        .worker_service
                        .component_service
                        .get_tool_deployment_state(
                            harness.environment_id,
                            harness.component_id,
                            harness.component_revision,
                        )
                        .await
                        .unwrap()
                        .unwrap()
                        .as_ref()
                        .clone();
                    let source = golem_common::model::tool::ToolSource::Host {
                        host_tool_id: "weather".to_string().try_into().unwrap(),
                        implementation_version: "1".into(),
                    };
                    state
                        .registered_tools
                        .get_mut(&ToolName::try_from("weather").unwrap())
                        .unwrap()
                        .registration
                        .source = source.clone();
                    harness.set_tool_deployment(state.clone());
                    harness.worker_service.component_service = Arc::new(StaticComponentService {
                        components,
                        tool_state: Some(state),
                        tool_queries: Mutex::new(vec![]),
                        revision_gate: Mutex::new(None),
                    });
                }
                let mut request = harness.tool_request();
                if owner_kind == "hosted" {
                    request.agent_id = Some(harness.keyed_agent_id());
                }
                if scheduled {
                    request.mode = NativeToolInvocationMode::Schedule;
                } else {
                    let mut output = harness.worker_client.invocation_output.lock().unwrap();
                    output.result = golem_common::model::AgentInvocationResult::ExternalTool {
                        result: Ok(
                            golem_common::model::tool::SerializableToolInvocationResult {
                                result: Some(Box::new(empty_constructor_parameters())),
                            },
                        ),
                    };
                }
                let response = harness
                    .worker_service
                    .invoke_tool_rest(
                        harness.environment_id,
                        request,
                        Some(RestHarness::tool_key()),
                        AuthCtx::system(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap();
                let id: OwnedInvocationId = response.invocation_id.parse().unwrap();
                assert_eq!(id.id(), response.idempotency_key);
                let expected = OwnedInvocationId::new(
                    // A standalone owner, native or component, is addressed by its tool; only a
                    // call hosted by an existing agent is addressed by that agent.
                    if owner_kind == "hosted" {
                        InvocationOwner::Agent(response.agent_id)
                    } else {
                        InvocationOwner::Tool(ToolName::try_from("weather").unwrap())
                    },
                    response.idempotency_key,
                );
                assert_eq!(id, expected);
                *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
                    response.idempotency_key,
                    golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Pending,
                    golem_api_grpc::proto::golem::workerexecutor::v1::InvocationKind::Tool,
                    Some("tool:weather/current".into()),
                ));
                let got = harness
                    .worker_service
                    .get_invocation(
                        harness.environment_id,
                        &id,
                        ClaimVisibility::Hidden,
                        AuthCtx::system(),
                        Surface::Rest,
                    )
                    .await
                    .unwrap();
                assert_eq!(got.summary.invocation_id, response.invocation_id);
                assert_eq!(got.summary.agent_id, response.agent_id);
            }
        }
    }

    #[test]
    fn every_call_site_check_belongs_to_its_part() {
        let agent_id = AgentId::from_parts(0, 9);
        let agent = super::DecisionAgentTarget {
            environment_id: EnvironmentId(Uuid::from_u128(1)),
            agent_type: AgentTypeName("Counter".to_string()),
            agent_id,
            fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf1))),
        };
        let owner = AgentOwnerPattern::parse(&format!("acme/shop/prod/cart/{agent_id}")).unwrap();
        for (site, access) in call_site_accesses() {
            let (operation, checks) = access
                .decision(agent.clone(), &owner)
                .unwrap_or_else(|error| panic!("{site}: {error}"));
            assert_checks_belong_to_parts(site, &operation, &checks);
        }
    }

    /// A gRPC tool start on an existing agent is the hosted exec of the REST door, not a create.
    #[test]
    fn grpc_tool_start_on_existing_agent_is_decided_as_hosted_exec() {
        use golem_api_grpc::proto::golem::worker::{
            AgentInvocationMode, ExternalToolInvocation, InvocationStart,
        };
        use golem_common::model::authority::CatalogOperation;

        let agent_id = AgentId::from_parts(0, 9);
        let target = super::DecisionAgentTarget {
            environment_id: EnvironmentId(Uuid::from_u128(1)),
            agent_type: AgentTypeName("Counter".to_string()),
            agent_id,
            fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf1))),
        };
        let owner = AgentOwnerPattern::parse(&format!("acme/shop/prod/cart/{agent_id}")).unwrap();
        let start = InvocationStart {
            mode: AgentInvocationMode::Await as i32,
            method_name: None,
            external_tool: Some(ExternalToolInvocation {
                tool_name: "bash".to_string(),
                command_path: vec!["ls".to_string()],
                fresh_owner: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        // The access that `invoke_agent_session` builds.
        let access = super::session_start_access(&start);
        let (operation, _) = access.decision(target.clone(), &owner).unwrap();
        let (rest, _) =
            super::tool_access(false, None, AgentVerb::Invoke, "bash", &["ls".to_string()])
                .decision(target, &owner)
                .unwrap();
        assert_eq!(rest.name(), CatalogOperation::HostedExec);
        assert_eq!(operation.name(), CatalogOperation::HostedExec);
    }

    /// A fork or an update that an agent asks for over gRPC names the calling agent, which asks
    /// on its own authority. Without a named caller, the account of the request's token asks.
    #[test]
    fn a_fork_or_an_update_is_decided_for_the_caller_that_the_request_names() {
        use golem_common::model::authority::{CatalogOperation, Operation, Resource, Target};
        use golem_common::model::caller::{AgentPrincipal, Principal};

        let target = super::DecisionAgentTarget {
            environment_id: EnvironmentId(Uuid::from_u128(1)),
            agent_type: AgentTypeName("Counter".to_string()),
            agent_id: AgentId::from_parts(0, 9),
            fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf1))),
        };
        let calling_agent = Caller::entry(Principal::Agent(AgentPrincipal {
            issuer: "golem".to_string(),
            agent_id: Uuid::from_u128(0xa1),
            address: AgentId::from_parts(0, 10),
            fingerprint: AgentFingerprint(Uuid::from_u128(0xf2)),
            agent_type: AgentTypeName("Caller".to_string()),
            environment_id: EnvironmentId(Uuid::from_u128(1)),
        }));
        let auth = AuthCtx::agent_with_effective_surface(
            AccountId(Uuid::from_u128(3)),
            AccountEmail::new("acme@example.com".to_string()),
            EffectiveSurface::default(),
        );
        let entry = |operation| auth.entry_request("golem", operation);
        type AccessFor = fn(Option<Caller>) -> super::AgentAccess;
        let accesses: [(CatalogOperation, AccessFor); 2] = [
            (CatalogOperation::ForkAgent, super::AgentAccess::fork),
            (
                CatalogOperation::UpdateAgentRevision,
                super::AgentAccess::update_revision,
            ),
        ];
        for (operation, access) in accesses {
            let operation =
                Operation::single(operation, Resource::None, Target::Agent(target.clone()))
                    .unwrap();

            let named =
                access(Some(calling_agent.clone())).decision_request(operation.clone(), entry);
            assert_eq!(named.caller, calling_agent);
            assert!(named.principal.same_record(&calling_agent.immediate));

            let unnamed = access(None).decision_request(operation, entry);
            assert_eq!(unnamed.caller, auth.entry_caller("golem"));
        }
    }

    /// A lookup of an invocation's result reads the invocation that its final key names, with
    /// today's `view` check. A key that is not an invocation ID keeps today's view of the agent.
    #[test]
    fn a_lookup_reads_the_invocation_that_its_key_names() {
        use golem_api_grpc::proto::golem::worker::AgentInvocationMode;
        use golem_common::model::InvocationId;
        use golem_common::model::authority::{CatalogOperation, Target};

        let agent_id = AgentId::from_parts(0, 9);
        let target = super::DecisionAgentTarget {
            environment_id: EnvironmentId(Uuid::from_u128(1)),
            agent_type: AgentTypeName("Counter".to_string()),
            agent_id,
            fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf1))),
        };
        let owner = AgentOwnerPattern::parse(&format!("acme/shop/prod/cart/{agent_id}")).unwrap();
        let lookup = AgentInvocationMode::Lookup as i32;
        let method = "increment".to_string();
        let invocation = Uuid::from_u128(0x42);
        let key = invocation.to_string();
        for (site, access) in [
            (
                "lookup of a method",
                super::AgentAccess::invocation(lookup, Some(&method), Some(&key)),
            ),
            (
                "lookup without a method",
                super::AgentAccess::invocation(lookup, None, Some(&key)),
            ),
            (
                "tool lookup on an agent",
                super::tool_access(true, Some(&key), AgentVerb::View, "bash", &[]),
            ),
        ] {
            let (operation, checks) = access.decision(target.clone(), &owner).unwrap();
            assert_eq!(operation.name(), CatalogOperation::ReadInvocation, "{site}");
            assert!(
                matches!(
                    &operation.parts()[0].target,
                    Target::Invocation(read) if read.invocation_id == InvocationId(invocation)
                ),
                "{site}"
            );
            assert_eq!(access_view_checks(&checks), 1, "{site}");
        }

        let (operation, _) = super::AgentAccess::invocation(lookup, None, Some("not-an-id"))
            .decision(target, &owner)
            .unwrap();
        assert_eq!(operation.name(), CatalogOperation::ViewAgent);
    }

    /// The number of today's `agent : view` checks in `checks`.
    fn access_view_checks(checks: &[PartChecks]) -> usize {
        checks
            .iter()
            .filter_map(|checks| match checks {
                PartChecks::Checks(checks) => Some(checks),
                PartChecks::NotCheckedToday => None,
            })
            .flatten()
            .filter(|check| {
                matches!(
                    check,
                    PermissionTarget::Agent(ClassPermissionTarget {
                        verb: Some(AgentVerb::View),
                        ..
                    })
                )
            })
            .count()
    }

    /// A public session decides `invoke-agent` once, by agent ID as by key.
    #[test]
    async fn a_public_session_decides_once_by_agent_id_and_by_key() {
        let harness = RestHarness::new_with_output(
            AgentMode::Durable,
            OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u32())))),
        );
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let decisions = || harness.worker_service.decisions.lock().unwrap().len();

        let mut by_id = harness.public_invocation_start(IdempotencyKey::fresh());
        by_id.selector.target = PublicAgentTarget::Id {
            agent_id: harness.keyed_agent_id(),
            expected_fingerprint: Some(harness.worker_client.fingerprint),
        };
        for (target, start) in [
            (
                "by key",
                harness.public_invocation_start(IdempotencyKey::fresh()),
            ),
            ("by agent ID", by_id),
        ] {
            let before = decisions();
            harness
                .worker_service
                .invoke_public_agent_session_v1(
                    start,
                    Box::pin(stream::empty()),
                    AuthCtx::system(),
                    |_, _| panic!("stream-free input"),
                    Surface::Attach,
                )
                .await
                .unwrap_or_else(|error| panic!("{target}: {error:?}"));
            assert_eq!(decisions() - before, 1, "{target}");
        }
    }

    /// The checks that the service decides without an agent access: a tool call on a fresh owner
    /// agent, and a listing of the agents of a type.
    #[test]
    fn the_fresh_owner_and_listing_checks_belong_to_their_parts() {
        use golem_common::model::authority::{
            CatalogOperation, Operation, Resource, Target, ToolTarget,
        };

        let environment_id = EnvironmentId(Uuid::from_u128(1));
        let agent_type = AgentTypeName("Counter".to_string());
        let component = test_component(
            ComponentId(Uuid::from_u128(2)),
            environment_id,
            AccountId(Uuid::from_u128(3)),
            ComponentRevision::INITIAL,
            test_agent_type(agent_type.clone(), AgentMode::Durable),
        );

        let tool_call = Operation::single(
            CatalogOperation::InvokeTool,
            Resource::Command("ls".to_string()),
            Target::Tool(ToolTarget {
                environment_id,
                tool_name: ToolName::try_from("bash").unwrap(),
            }),
        )
        .unwrap();
        let fresh_owner = super::agent_owner(&component, AgentId::from_parts(0, 9), None);
        let fresh_owner_check =
            super::AgentPermission::Agent(AgentVerb::Invoke, AgentResourcePattern::Any)
                .target(fresh_owner);
        assert_checks_belong_to_parts(
            "tool call on a fresh owner",
            &tool_call,
            &[vec![fresh_owner_check].into()],
        );

        let listing = super::list_agents(&component).unwrap();
        let type_check = super::agent_type_check(&component, &agent_type);
        assert_checks_belong_to_parts("list agents", &listing, &[vec![type_check].into()]);
    }

    #[path = "provisional_dynamic_retry/tests.rs"]
    mod provisional_dynamic_retry;
    #[path = "tool_lookup/tests.rs"]
    mod tool_lookup;
}
