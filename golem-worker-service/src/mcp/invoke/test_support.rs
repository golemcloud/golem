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

use crate::service::agent_resolution_cache::AgentResolutionCache;
use crate::service::agent_types::AgentTypeResolver;
use crate::service::auth::{AuthService, AuthServiceError};
use crate::service::component::{ComponentService, ComponentServiceError};
use crate::service::limit::{LimitService, LimitServiceError};
use crate::service::worker::{
    ExistingAgent, RoutedTarget, WorkerClient, WorkerResult, WorkerService, WorkerServiceError,
    WorkerStream,
};
use async_trait::async_trait;
use futures::future::BoxFuture;
use golem_api_grpc::proto::golem::worker::{InvocationContext, LogEvent};
use golem_common::base_model::component_metadata::KnownExports;
use golem_common::model::AgentInvocationOutput;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentMetadataDto, RegisteredAgentType, RegisteredAgentTypeImplementer,
    ResolvedRevert, RevertWorkerTarget,
};
use golem_common::model::agent::{AgentMode, AgentTypeName, Snapshotting};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::caller::Caller;
use golem_common::model::card::StoredCard;
use golem_common::model::component::{
    CanonicalFilePath, ComponentId, ComponentName, ComponentRevision, PluginPriority,
};
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::diff::Hash;
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::filesystem::{FileByteSelection, FileReadMode};
use golem_common::model::oplog::{OplogCursor, OplogIndex};
use golem_common::model::type_id::{TypeId, TypeIdKind};
use golem_common::model::{
    AgentFilter, AgentFingerprint, AgentId, IdempotencyKey, PromiseId, ScanCursor,
};
use golem_common::schema::{AgentConstructorSchema, AgentTypeSchema, SchemaGraph};
use golem_service_base::clients::registry::{
    RegistryService, RegistryServiceError, ResolvedTypeId,
};
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::component::Component;
use golem_service_base::model::{ComponentFileSystemNode, FileReadResponse, GetOplogResponse};
use jiff::Timestamp;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// The registry of the harness: its environment's current deployment has the one agent type.
#[derive(Clone)]
struct HarnessRegistryService {
    environment_id: EnvironmentId,
    consumer: golem_common::model::environment::EnvironmentIdentity,
    tool_state: golem_common::model::tool::ToolDeploymentState,
    registered: RegisteredAgentType,
    native_tool_type_id: TypeId,
}

#[async_trait]
impl RegistryService for HarnessRegistryService {
    async fn get_environment_owner(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<golem_common::model::environment::EnvironmentIdentity, RegistryServiceError> {
        assert_eq!(environment_id, self.environment_id);
        Ok(self.consumer.clone())
    }

    async fn resolve_tool_type_id(
        &self,
        environment_id: EnvironmentId,
        tool_name: &golem_common::model::tool::ToolName,
    ) -> Result<Option<TypeId>, RegistryServiceError> {
        assert_eq!(environment_id, self.environment_id);
        Ok((tool_name.as_str() == "native").then_some(self.native_tool_type_id))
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
    ) -> Result<golem_service_base::model::AccountResourceLimits, RegistryServiceError> {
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
    ) -> Result<Vec<golem_common::model::agent::RegisteredAgentType>, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_agent_type(
        &self,
        _: EnvironmentId,
        _: ComponentId,
        _: ComponentRevision,
        _: &AgentTypeName,
    ) -> Result<golem_common::model::agent::RegisteredAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_agent_type_by_names(
        &self,
        _: &golem_common::model::application::ApplicationName,
        _: &golem_common::model::environment::EnvironmentName,
        _: &AgentTypeName,
        _: Option<golem_common::model::deployment::DeploymentRevision>,
        _: Option<&str>,
        _: &AuthCtx,
    ) -> Result<golem_common::model::agent::ResolvedAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_type_id(
        &self,
        environment_id: EnvironmentId,
        type_id: TypeId,
    ) -> Result<Option<ResolvedTypeId>, RegistryServiceError> {
        Ok(
            (environment_id == self.environment_id && type_id == self.registered.type_id).then(
                || ResolvedTypeId {
                    kind: TypeIdKind::AgentType,
                    name: self.registered.agent_type.type_name.0.clone(),
                    implemented_by: Some(self.registered.implemented_by.clone()),
                },
            ),
        )
    }

    async fn get_deployed_agent_type(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
    ) -> Result<Option<RegisteredAgentType>, RegistryServiceError> {
        Ok((environment_id == self.environment_id
            && *agent_type_name == self.registered.agent_type.type_name)
            .then(|| self.registered.clone()))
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
        _: EnvironmentId,
    ) -> Result<golem_service_base::model::environment::EnvironmentState, RegistryServiceError>
    {
        Ok(golem_service_base::model::environment::EnvironmentState {
            agent_deployment_details: HashMap::new(),
            agent_secrets: HashMap::new(),
            retry_policies: vec![],
            tool_deployment: Some(self.tool_state.clone()),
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

/// The implementation behind the declaration `native`: one command without byte streams.
fn native_tool_definition() -> golem_common::schema::tool::Tool {
    use golem_common::schema::tool::{
        CommandBody, CommandNode, CommandTree, Doc, Positionals, Tool,
    };
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        schema: SchemaGraph::empty(),
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "native-implementation".to_string(),
                aliases: vec![],
                doc: Doc::default(),
                http: None,
                globals: Default::default(),
                subcommands: vec![],
                body: Some(CommandBody {
                    prompt_hint: None,
                    positionals: Positionals::default(),
                    options: vec![],
                    flags: vec![],
                    constraints: vec![],
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: None,
                    errors: vec![],
                    annotations: None,
                }),
            }],
        },
    }
}

struct StaticComponentService {
    component: Component,
    tool_state: golem_common::model::tool::ToolDeploymentState,
}

#[async_trait]
impl ComponentService for StaticComponentService {
    async fn invalidate_current(&self) {}

    async fn get_tool_deployment_state(
        &self,
        _: EnvironmentId,
        component_id: ComponentId,
        _: ComponentRevision,
    ) -> Result<Option<Arc<golem_common::model::tool::ToolDeploymentState>>, ComponentServiceError>
    {
        Ok((self.component.id == component_id).then(|| Arc::new(self.tool_state.clone())))
    }

    async fn get_current_by_id_in_cache(&self, component_id: ComponentId) -> Option<Component> {
        (self.component.id == component_id).then(|| self.component.clone())
    }

    async fn get_current_by_id_uncached(
        &self,
        component_id: ComponentId,
    ) -> Result<Component, ComponentServiceError> {
        if self.component.id == component_id {
            Ok(self.component.clone())
        } else {
            Err(ComponentServiceError::ComponentNotFound)
        }
    }

    async fn get_revision(
        &self,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Component, ComponentServiceError> {
        if self.component.id == component_id && self.component.revision == component_revision {
            Ok(self.component.clone())
        } else {
            Err(ComponentServiceError::ComponentNotFound)
        }
    }

    async fn get_all_revisions(
        &self,
        component_id: ComponentId,
    ) -> Result<Vec<Component>, ComponentServiceError> {
        if self.component.id == component_id {
            Ok(vec![self.component.clone()])
        } else {
            Err(ComponentServiceError::ComponentNotFound)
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

pub(crate) struct FileReadCall {
    pub agent_id: AgentId,
    pub target: RoutedTarget,
    pub path: String,
    pub selection: FileByteSelection,
    pub mode: FileReadMode,
    pub environment_id: EnvironmentId,
    pub account_id: AccountId,
    pub auth: AuthCtx,
}

#[derive(Default)]
pub(crate) struct FileReadMock {
    pub calls: Mutex<Vec<FileReadCall>>,
    pub responses: Mutex<VecDeque<BoxFuture<'static, WorkerResult<FileReadResponse>>>>,
}

pub(crate) struct CreateCall {
    pub target: RoutedTarget,
    pub auth: AuthCtx,
    pub caller: Caller,
    pub idempotency_key: Option<IdempotencyKey>,
    pub environment_id: EnvironmentId,
    pub environment_variables: HashMap<String, String>,
    pub config: Vec<AgentConfigEntryDto>,
    pub ignore_already_existing: bool,
}

#[derive(Default)]
pub(crate) struct CreateMock {
    pub calls: Mutex<Vec<CreateCall>>,
    pub responses: Mutex<VecDeque<BoxFuture<'static, WorkerResult<AgentFingerprint>>>>,
}

pub(crate) struct RecordedInvocationContext {
    pub auth: AuthCtx,
    pub caller: golem_api_grpc::proto::golem::component::Caller,
    pub context: Option<InvocationContext>,
    pub idempotency_key: IdempotencyKey,
    pub supplied_key: Option<IdempotencyKey>,
    pub request_key: golem_common::model::InvocationRequestKey,
    pub freshness: golem_common::model::agent::InvocationFreshnessDisposition,
}

/// How the recording worker client answers an invocation session, which a native tool call
/// opens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum NativeSessions {
    /// The session is refused.
    Refuse,
    /// The session is accepted and never answers; its request stream is kept for the test.
    Hold,
    /// As [`Self::Hold`], but the session answers with a successful tool result when the test
    /// calls [`InvocationHarness::release_native_session`].
    HoldUntilReleased,
    /// The session follows the next start of [`InvocationTable::starts`]: an accepted start of
    /// an unknown invocation joins the table as running, and takes its scripted state and result
    /// when the session sends `Finished`. As the executor does, the session refuses an attempt
    /// ID that is not a UUIDv4.
    Scripted,
    /// The executor rejects the start: it selected the tool from another deployment revision.
    RejectDeploymentRevision,
    /// The session is refused before it opens, because the tool lookup after authorization
    /// found another deployment revision.
    RefuseDeploymentRevision,
}

/// How a [`NativeSessions::Scripted`] session answers its start.
#[derive(Clone, Debug)]
pub(crate) enum ScriptedSession {
    /// Accepted, and `Finished` at once.
    Finishes,
    /// Accepted, and open until the test ends it.
    Runs,
    /// Accepted, then `AttachmentRevoked` and the end of the responses. The executor answers so
    /// a repeated attempt of a finished request whose earlier session detached, as when the
    /// worker client sends the opening frame of a session again. A new attempt of that request
    /// is refused with `AttemptConflict` instead.
    Detaches,
    /// Accepted, then a transport error. The invocation runs on, and finishes after its next
    /// status read.
    Breaks,
    /// Accepted, then `Finished` with a failure while the invocation still runs, as after an
    /// operator interrupt. The invocation finishes after its second status read.
    FinishesWithFailure,
    /// Rejected before acceptance with `reason`. An `AttemptConflict` names a key that a racing
    /// send admitted, so the scripted invocation joins the table when it is not known.
    Rejects(golem_api_grpc::proto::golem::worker::InvocationRejectionReason),
}

/// An agent method invocation that the recording worker client knows, as the executor folds it.
#[derive(Clone, Debug)]
pub(crate) struct ScriptedInvocation {
    pub(crate) id: golem_common::model::InvocationId,
    pub(crate) operation: String,
    pub(crate) state: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState,
    pub(crate) cancel_requested: bool,
    /// The time of the last status change, in seconds since the epoch.
    pub(crate) changed_at: i64,
    /// The recorded result of a finished invocation.
    pub(crate) result: Option<golem_common::schema::SchemaValue>,
}

/// The invocations of the recording worker client, newest status change first, and the calls
/// that read and change them.
#[derive(Default)]
pub(crate) struct InvocationTable {
    pub(crate) invocations: Vec<ScriptedInvocation>,
    /// What the next [`NativeSessions::Scripted`] sessions accept, and whether each finishes at
    /// once.
    pub(crate) starts: VecDeque<(ScriptedInvocation, ScriptedSession)>,
    /// The invocations that finish after that many more status reads, in their finished state.
    pub(crate) settling: Vec<(ScriptedInvocation, usize)>,
    pub(crate) gets: Vec<golem_common::model::InvocationId>,
    pub(crate) lists: Vec<golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsRequest>,
    pub(crate) cancels: Vec<golem_common::model::InvocationId>,
}

impl InvocationTable {
    fn find(
        &mut self,
        id: &golem_common::model::InvocationId,
    ) -> WorkerResult<&mut ScriptedInvocation> {
        self.invocations
            .iter_mut()
            .find(|invocation| invocation.id == *id)
            .ok_or_else(|| WorkerServiceError::InvocationNotFound(id.to_string()))
    }
}

impl ScriptedInvocation {
    fn summary(&self) -> golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary {
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary {
            invocation_id: Some(self.id.0.into()),
            state: self.state as i32,
            kind: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationKind::Method as i32,
            operation: Some(self.operation.clone()),
            accepted_at: None,
            changed_at: Some(prost_types::Timestamp {
                seconds: self.changed_at,
                nanos: 0,
            }),
            cancel_requested: self.cancel_requested,
        }
    }
}

/// The invocation sessions that the recording worker client received.
pub(crate) struct NativeSessionLog {
    pub(crate) mode: NativeSessions,
    /// The idempotency key of each session's start.
    pub(crate) keys: Vec<Arc<str>>,
    pub(crate) starts: Vec<golem_api_grpc::proto::golem::worker::InvocationStart>,
    pub(crate) public_session_creation:
        Option<golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess>,
    pub(crate) appends:
        Vec<golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotRequest>,
    /// The rest of each held session's request stream, after its start.
    pub(crate) tails: VecDeque<crate::service::worker::InvocationRequestStream>,
    /// The release of each session held until released, oldest first.
    pub(crate) releases: VecDeque<tokio::sync::oneshot::Sender<()>>,
    /// The number of sessions received so far.
    pub(crate) opened: tokio::sync::watch::Sender<usize>,
}

struct RecordingWorkerClient {
    component_id: ComponentId,
    agent_ids: Arc<Mutex<Vec<AgentId>>>,
    targets: Arc<Mutex<Vec<RoutedTarget>>>,
    metadata: Arc<Mutex<HashMap<AgentId, AgentMetadataDto>>>,
    metadata_reads: Arc<Mutex<Vec<AgentId>>>,
    prepared_agent_ids: Arc<Mutex<Vec<AgentId>>>,
    method_params: Arc<Mutex<Vec<Option<golem_common::model::agent::AgentMethodInput>>>>,
    durable_stream_controls: Arc<Mutex<Vec<
        golem_api_grpc::proto::golem::workerexecutor::v1::DurableStreamAttachmentControlRequest,
    >>>,
    durable_stream_forks: Arc<Mutex<Vec<
        golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotRequest,
    >>>,
    durable_stream_fork_result: Arc<Mutex<Option<
        golem_api_grpc::proto::golem::workerexecutor::v1::fork_stream_slot_response::Result,
    >>>,
    durable_stream_reads: Arc<Mutex<VecDeque<
        Option<golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess>,
    >>>,
    durable_stream_read_requests: Arc<Mutex<Vec<
        golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotRequest,
    >>>,
    durable_stream_creations: Arc<Mutex<VecDeque<
        golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess,
    >>>,
    contexts: Arc<Mutex<Vec<RecordedInvocationContext>>>,
    invocation_output: AgentInvocationOutput,
    file_reads: Arc<FileReadMock>,
    creates: Arc<CreateMock>,
    native_sessions: Arc<Mutex<NativeSessionLog>>,
    invocations: Arc<Mutex<InvocationTable>>,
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
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        account_id: AccountId,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
        invocation_context: Option<InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        _ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        _idempotency_key: Option<IdempotencyKey>,
        _freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        _invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
    ) -> WorkerResult<(AgentId, AgentFingerprint)> {
        let agent_id = target.agent_id;
        let _ = (
            environment_variables,
            config,
            ignore_already_existing,
            account_id,
            environment_id,
            auth_ctx,
            invocation_context,
            caller,
        );
        self.prepared_agent_ids.lock().unwrap().push(agent_id);
        Ok((agent_id, AgentFingerprint::new()))
    }

    async fn create(
        &self,
        target: &RoutedTarget,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        _: AccountId,
        environment_id: EnvironmentId,
        auth: AuthCtx,
        _: Option<InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        _ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        _: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
    ) -> WorkerResult<(AgentId, AgentFingerprint)> {
        self.creates.calls.lock().unwrap().push(CreateCall {
            target: target.clone(),
            auth,
            caller: Caller::try_from(caller).unwrap(),
            idempotency_key,
            environment_id,
            environment_variables,
            config,
            ignore_already_existing,
        });
        let response = self
            .creates
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted worker create response");
        response
            .await
            .map(|fingerprint| (target.agent_id, fingerprint))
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
        _: &AgentId,
        _: EnvironmentId,
        _: AgentFingerprint,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn complete_promise(
        &self,
        _: &PromiseId,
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
        _: AgentFingerprint,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn simulate_crash(
        &self,
        _: &AgentId,
        _: EnvironmentId,
        _: AgentFingerprint,
        _: Caller,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn get_metadata(
        &self,
        agent_id: &AgentId,
        _: EnvironmentId,
        _: bool,
        _: AuthCtx,
    ) -> WorkerResult<ExistingAgent> {
        self.metadata_reads.lock().unwrap().push(*agent_id);
        self.metadata
            .lock()
            .unwrap()
            .get(agent_id)
            .cloned()
            .map(|metadata| ExistingAgent {
                state_oplog_index: metadata.last_oplog_index,
                metadata,
                component_id: Some(self.component_id),
                standalone_tool: None,
                standalone_tool_input: None,
                retained_start: None,
            })
            .ok_or(WorkerServiceError::AgentNotFound(*agent_id))
    }

    async fn get_metadata_with_tool_input(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        include_retained_start: bool,
        accepted_tool_input: Option<(AgentFingerprint, golem_common::model::InvocationId)>,
        auth: AuthCtx,
    ) -> WorkerResult<ExistingAgent> {
        if accepted_tool_input.is_some() {
            return Err(WorkerServiceError::Internal(
                "MCP test client has no accepted standalone input".into(),
            ));
        }
        self.get_metadata(agent_id, environment_id, include_retained_start, auth)
            .await
    }

    async fn find_metadata(
        &self,
        _: TypeId,
        _: Option<AgentFilter>,
        _: ScanCursor,
        _: u64,
        _: bool,
        _: Option<golem_common::model::PageScanRequest>,
        _: EnvironmentId,
        _: AuthCtx,
    ) -> WorkerResult<crate::service::worker::FoundAgents<ExistingAgent>> {
        unimplemented!()
    }

    async fn resume(
        &self,
        _: &AgentId,
        _: bool,
        _: bool,
        _: EnvironmentId,
        _: AgentFingerprint,
        _: Caller,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn update(
        &self,
        _: &AgentId,
        _: golem_common::model::agent::AgentUpdateMode,
        _: ComponentRevision,
        _: bool,
        _: golem_common::model::caller::Caller,
        _: EnvironmentId,
        _: AgentFingerprint,
        _: AuthCtx,
    ) -> WorkerResult<OplogIndex> {
        Ok(OplogIndex::INITIAL)
    }

    async fn get_oplog(
        &self,
        _: &AgentId,
        _: Option<OplogIndex>,
        _: Option<OplogCursor>,
        _: u64,
        _: Option<crate::service::worker::OplogRangeRead>,
        _: golem_common::model::caller::ClaimVisibility,
        _: EnvironmentId,
        _: golem_common::model::AgentFingerprint,
        _: AuthCtx,
    ) -> Result<GetOplogResponse, crate::service::worker::WorkerServiceError> {
        unimplemented!()
    }

    async fn search_oplog(
        &self,
        _: &AgentId,
        _: Option<OplogCursor>,
        _: u64,
        _: String,
        _: golem_common::model::caller::ClaimVisibility,
        _: EnvironmentId,
        _: golem_common::model::AgentFingerprint,
        _: AuthCtx,
    ) -> Result<GetOplogResponse, crate::service::worker::WorkerServiceError> {
        unimplemented!()
    }

    async fn get_agent_log(
        &self,
        _: &AgentId,
        _: Option<OplogCursor>,
        _: u64,
        _: EnvironmentId,
        _: golem_common::model::AgentFingerprint,
        _: AuthCtx,
    ) -> Result<GetOplogResponse, crate::service::worker::WorkerServiceError> {
        unimplemented!()
    }

    async fn get_oplog_entry(
        &self,
        _: &AgentId,
        _: OplogIndex,
        _: Option<golem_common::model::component::ComponentRevision>,
        _: Option<golem_common::model::oplog::OplogRevisionScan>,
        _: Option<golem_common::model::oplog::OplogScanAllowance>,
        _: golem_common::model::caller::ClaimVisibility,
        _: EnvironmentId,
        _: golem_common::model::AgentFingerprint,
        _: AuthCtx,
    ) -> Result<
        golem_common::model::oplog::PublicOplogEntryRead,
        crate::service::worker::WorkerServiceError,
    > {
        unimplemented!()
    }

    async fn get_file_system_node(
        &self,
        _: &AgentId,
        _: CanonicalFilePath,
        _: golem_common::model::filesystem::FileReadMode,
        _: EnvironmentId,
        _: AccountId,
        _: AuthCtx,
    ) -> WorkerResult<(
        golem_common::model::filesystem::FileReadSource,
        Vec<ComponentFileSystemNode>,
    )> {
        unimplemented!()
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
        selection: FileByteSelection,
        mode: FileReadMode,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth: AuthCtx,
    ) -> WorkerResult<golem_service_base::model::FileReadResponse> {
        self.file_reads.calls.lock().unwrap().push(FileReadCall {
            agent_id: target.agent_id,
            target: target.clone(),
            path: path.to_string(),
            selection,
            mode,
            environment_id,
            account_id,
            auth,
        });
        let response = self
            .file_reads
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected file read");
        response.await
    }

    async fn activate_plugin(
        &self,
        _: &AgentId,
        _: PluginPriority,
        _: EnvironmentId,
        _: AgentFingerprint,
        _: Caller,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn deactivate_plugin(
        &self,
        _: &AgentId,
        _: PluginPriority,
        _: EnvironmentId,
        _: AgentFingerprint,
        _: Caller,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn fork_worker(
        &self,
        _: &AgentId,
        _: &AgentId,
        _: OplogIndex,
        _: EnvironmentId,
        _: AccountId,
        _: AccountEmail,
        _: Caller,
        _: AgentFingerprint,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn revert_worker(
        &self,
        _: &AgentId,
        _: RevertWorkerTarget,
        _: Option<ResolvedRevert>,
        _: EnvironmentId,
        _: AgentFingerprint,
        _: Caller,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
    }

    async fn resolve_revert_last_invocations(
        &self,
        _: &AgentId,
        _: u64,
        _: EnvironmentId,
        _: AuthCtx,
    ) -> WorkerResult<ResolvedRevert> {
        unimplemented!()
    }

    /// Withdraws a pending invocation, and records a request for a started one, as the
    /// executor does; a finished invocation keeps its state.
    async fn cancel_invocation(
        &self,
        _: &AgentId,
        id: &golem_common::model::InvocationId,
        _: EnvironmentId,
        _: Option<Caller>,
        _: AuthCtx,
        _: Option<AgentFingerprint>,
    ) -> WorkerResult<bool> {
        use golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState as State;
        let mut table = self.invocations.lock().unwrap();
        table.cancels.push(*id);
        let invocation = table.find(id)?;
        Ok(match invocation.state {
            State::Pending | State::Scheduled => {
                invocation.state = State::Cancelled;
                true
            }
            State::Completed | State::Failed | State::Cancelled | State::BackgroundFailed => false,
            _ => {
                invocation.cancel_requested = true;
                true
            }
        })
    }

    async fn get_invocation(
        &self,
        _: &AgentId,
        id: &golem_common::model::InvocationId,
        _: EnvironmentId,
        _: crate::service::worker::InvocationCallerRead,
        _: AuthCtx,
    ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::GetInvocationSuccess> {
        let mut table = self.invocations.lock().unwrap();
        table.gets.push(*id);
        let summary = table.find(id)?.summary();
        if let Some(position) = table
            .settling
            .iter()
            .position(|(settling, _)| settling.id == *id)
        {
            table.settling[position].1 -= 1;
            if table.settling[position].1 == 0 {
                let (finished, _) = table.settling.remove(position);
                *table.find(id)? = finished;
            }
        }
        Ok(
            golem_api_grpc::proto::golem::workerexecutor::v1::GetInvocationSuccess {
                invocation: Some(summary),
                caller: None,
                request_index: None,
            },
        )
    }

    /// Lists the table's invocations of the request's operation and states, in table order.
    /// The cursor is the position after the previous page.
    async fn list_invocations(
        &self,
        _: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsRequest,
        _: EnvironmentId,
        _: AuthCtx,
    ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsSuccess>
    {
        let mut table = self.invocations.lock().unwrap();
        table.lists.push(request.clone());
        let matching = table
            .invocations
            .iter()
            .filter(|invocation| {
                request
                    .operation
                    .as_ref()
                    .is_none_or(|operation| *operation == invocation.operation)
                    && (request.states.is_empty()
                        || request.states.contains(&(invocation.state as i32)))
                    && request
                        .since
                        .is_none_or(|since| invocation.changed_at >= since.seconds)
            })
            .collect::<Vec<_>>();
        let start = match request.cursor {
            Some(cursor) => cursor.value.parse::<usize>().map_err(|_| {
                WorkerServiceError::GolemError(
                    golem_service_base::error::worker_executor::WorkerExecutorError::invalid_request(
                        "invalid cursor",
                    ),
                )
            })?,
            None => 0,
        };
        let page_size = if request.page_size == 0 {
            100
        } else {
            request.page_size as usize
        };
        let end = (start + page_size).min(matching.len());
        Ok(
            golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsSuccess {
                invocations: matching[start..end]
                    .iter()
                    .map(|invocation| invocation.summary())
                    .collect(),
                next_cursor: (end < matching.len()).then(|| {
                    golem_api_grpc::proto::golem::worker::Cursor {
                        value: end.to_string(),
                    }
                }),
            },
        )
    }

    /// Answers a result lookup with the recorded result of the table's invocation.
    async fn invoke_agent_session_one_shot(
        &self,
        agent_id: &AgentId,
        start: golem_api_grpc::proto::golem::worker::InvocationStart,
    ) -> WorkerResult<AgentInvocationOutput> {
        let key = start
            .idempotency_key
            .ok_or_else(|| WorkerServiceError::Internal("a lookup without a key".into()))?;
        let id = golem_common::model::InvocationId(key.value.parse().map_err(|_| {
            WorkerServiceError::Internal("the test client looks up invocations only".into())
        })?);
        let mut table = self.invocations.lock().unwrap();
        let invocation = table.find(&id)?;
        // As the executor does, the lookup of a failed invocation answers its recorded failure.
        if invocation.state
            == golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Failed
        {
            return Err(WorkerServiceError::GolemError(
                golem_service_base::error::worker_executor::WorkerExecutorError::invalid_request(
                    "the handler failed",
                ),
            ));
        }
        let output = invocation.result.clone().ok_or_else(|| {
            WorkerServiceError::Internal("the invocation has no recorded result".into())
        })?;
        Ok(AgentInvocationOutput {
            result: golem_common::model::agent::AgentInvocationResult::AgentMethod { output },
            consumed_fuel: None,
            invocation_status: None,
            component_revision: None,
            agent_id: Some(*agent_id),
            idempotency_key: Some(id),
            oplog_index: None,
            agent_fingerprint: None,
            background_failure: None,
        })
    }

    async fn lookup_invocations(
        &self,
        _: &AgentId,
        _: &golem_common::model::IdempotencyScope,
        _: &IdempotencyKey,
        _: Option<String>,
        _: EnvironmentId,
        _: AuthCtx,
    ) -> WorkerResult<Vec<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary>>
    {
        unimplemented!()
    }

    async fn invoke_agent(
        &self,
        target: &RoutedTarget,
        method_name: Option<String>,
        method_params: Option<golem_common::model::agent::AgentMethodInput>,
        _: i32,
        _: Option<::prost_types::Timestamp>,
        request_key: golem_common::model::InvocationRequestKey,
        supplied_key: Option<IdempotencyKey>,
        context: Option<InvocationContext>,
        freshness: golem_common::model::agent::InvocationFreshnessDisposition,
        _: Vec<golem_common::model::agent::AgentConfigEntryDto>,
        _: EnvironmentId,
        _: AccountId,
        auth: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
        _ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        _: Option<golem_api_grpc::proto::golem::worker::EncodedScopeCard>,
        _: Option<AgentFingerprint>,
        _requires_own_record: bool,
    ) -> WorkerResult<AgentInvocationOutput> {
        self.agent_ids.lock().unwrap().push(target.agent_id);
        self.targets.lock().unwrap().push(target.clone());
        self.method_params.lock().unwrap().push(method_params);
        self.contexts
            .lock()
            .unwrap()
            .push(RecordedInvocationContext {
                auth,
                caller,
                context,
                idempotency_key: request_key.owner_key(method_name.as_deref().unwrap_or_default()),
                supplied_key,
                request_key,
                freshness,
            });
        Ok(self.invocation_output.clone())
    }

    async fn create_stream_session(
        &self,
        _: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess>
    {
        let start = request.invocation.expect("session invocation");
        assert!(start.captured_method_input.is_none());
        let input = start.input.clone().expect("native input");
        self.method_params.lock().unwrap().push(Some(
            golem_common::model::agent::AgentMethodInput::Native(
                golem_common::model::agent::NativeMethodInput::capture(input, vec![])
                    .unwrap()
                    .0,
            ),
        ));
        let mut log = self.native_sessions.lock().unwrap();
        log.keys.push(Arc::from(request.public_session_id));
        log.starts.push(start);
        if let Some(success) = self.durable_stream_creations.lock().unwrap().pop_front() {
            return Ok(success);
        }
        if let Some(success) = &log.public_session_creation {
            return Ok(success.clone());
        }
        Err(WorkerServiceError::Internal(
            "durable stream sessions are not supported by this worker client".to_string(),
        ))
    }

    async fn invoke_agent_session(
        &self,
        _: &AgentId,
        request: crate::service::worker::InvocationRequestStream,
    ) -> WorkerResult<crate::service::worker::InvocationResponseStream> {
        let (start, tail) = futures::StreamExt::into_future(request).await;
        if let Some(golem_api_grpc::proto::golem::worker::InvocationRequest {
            request:
                Some(golem_api_grpc::proto::golem::worker::invocation_request::Request::Start(start)),
        }) = &start
        {
            if let Some(input) = &start.captured_method_input {
                self.method_params.lock().unwrap().push(Some(
                    golem_common::serialization::deserialize(input).unwrap(),
                ));
            }
            self.native_sessions
                .lock()
                .unwrap()
                .starts
                .push(start.clone());
        }
        let key = match start.and_then(|start| start.request) {
            Some(golem_api_grpc::proto::golem::worker::invocation_request::Request::Start(
                start,
            )) => start.idempotency_key.map(|key| key.value),
            _ => None,
        };
        let mut log = self.native_sessions.lock().unwrap();
        log.keys.push(Arc::from(key.unwrap_or_default()));
        let answer: crate::service::worker::InvocationResponseStream = match log.mode {
            NativeSessions::Refuse => {
                log.opened.send_modify(|opened| *opened += 1);
                return Err(WorkerServiceError::Internal(
                    "invocation session refused".to_string(),
                ));
            }
            NativeSessions::RefuseDeploymentRevision => {
                log.opened.send_modify(|opened| *opened += 1);
                return Err(golem_service_base::error::worker_executor::WorkerExecutorError::DeploymentRevisionMismatch {
                    expected: golem_common::model::deployment::DeploymentRevision::INITIAL,
                    actual: golem_common::model::deployment::DeploymentRevision::INITIAL
                        .next()
                        .unwrap(),
                }
                .into());
            }
            NativeSessions::Hold => {
                log.tails.push_back(tail);
                Box::pin(futures::stream::pending())
            }
            NativeSessions::Scripted => {
                use golem_api_grpc::proto::golem::worker::{
                    AttachmentRevoked, InvocationAccepted, InvocationRejected,
                    InvocationRejectionReason, InvocationResponse, InvocationSessionCompletion,
                    invocation_response, invocation_session_completion,
                };
                use golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState;
                let respond = |response: invocation_response::Response| -> Result<
                    InvocationResponse,
                    tonic::Status,
                > {
                    Ok(InvocationResponse {
                        response: Some(response),
                    })
                };
                let attempt = log
                    .starts
                    .last()
                    .and_then(|start| start.attempt_id)
                    .map(uuid::Uuid::from);
                if attempt.is_none_or(|attempt| {
                    attempt.is_nil() || attempt.get_version() != Some(uuid::Version::Random)
                }) {
                    let rejected = respond(invocation_response::Response::Rejected(
                        InvocationRejected {
                            reason: InvocationRejectionReason::Validation as i32,
                            error: "streaming attempt must be a non-nil UUIDv4".into(),
                            ..Default::default()
                        },
                    ));
                    return Ok(Box::pin(futures::stream::once(async move { rejected })));
                }
                let mut table = self.invocations.lock().unwrap();
                let (finished, session) = table
                    .starts
                    .pop_front()
                    .expect("a scripted invocation start");
                if let ScriptedSession::Rejects(reason) = session {
                    // A refused attempt names a key that a racing send admitted.
                    if reason == InvocationRejectionReason::AttemptConflict
                        && table.find(&finished.id).is_err()
                    {
                        table.invocations.insert(0, finished);
                    }
                    let rejected = respond(invocation_response::Response::Rejected(
                        InvocationRejected {
                            reason: reason as i32,
                            error: format!("{reason:?}: scripted"),
                            ..Default::default()
                        },
                    ));
                    return Ok(Box::pin(futures::stream::once(async move { rejected })));
                }
                let accepted = respond(invocation_response::Response::Accepted(
                    InvocationAccepted {
                        idempotency_key: Some(finished.id.0.into()),
                        ..Default::default()
                    },
                ));
                if table.find(&finished.id).is_err() {
                    table.invocations.insert(
                        0,
                        ScriptedInvocation {
                            state: InvocationLifecycleState::Running,
                            result: None,
                            ..finished.clone()
                        },
                    );
                }
                let accepted = futures::stream::once(async move { accepted });
                match session {
                    ScriptedSession::Rejects(_) => unreachable!(),
                    ScriptedSession::Runs => {
                        log.tails.push_back(tail);
                        Box::pin(futures::StreamExt::chain(
                            accepted,
                            futures::stream::pending(),
                        ))
                    }
                    ScriptedSession::Detaches => {
                        let revoked = respond(invocation_response::Response::AttachmentRevoked(
                            AttachmentRevoked {
                                details: "the attachment of an earlier attempt detached".into(),
                            },
                        ));
                        Box::pin(futures::StreamExt::chain(
                            accepted,
                            futures::stream::once(async move { revoked }),
                        ))
                    }
                    ScriptedSession::FinishesWithFailure => {
                        table.settling.push((finished, 2));
                        let failed = respond(invocation_response::Response::Finished(
                            InvocationSessionCompletion {
                                outcome: Some(invocation_session_completion::Outcome::Failure(
                                    golem_api_grpc::proto::golem::worker::InvocationFailure {
                                        message: "the agent was interrupted".into(),
                                        ..Default::default()
                                    },
                                )),
                            },
                        ));
                        Box::pin(futures::StreamExt::chain(
                            accepted,
                            futures::stream::once(async move { failed }),
                        ))
                    }
                    ScriptedSession::Breaks => {
                        table.settling.push((finished, 1));
                        Box::pin(futures::StreamExt::chain(
                            accepted,
                            futures::stream::once(async {
                                Err(tonic::Status::unavailable("the session's transport broke"))
                            }),
                        ))
                    }
                    ScriptedSession::Finishes => {
                        let invocations = self.invocations.clone();
                        // As the executor does, a session whose request stream ended before the
                        // invocation finished ends without `Finished`, and the invocation runs on.
                        let completion = futures::StreamExt::filter_map(
                            futures::stream::once(async move {
                                let mut tail = tail;
                                if let Some(None) = futures::FutureExt::now_or_never(
                                    futures::StreamExt::next(&mut tail),
                                ) {
                                    return None;
                                }
                                let mut table = invocations.lock().unwrap();
                                if let Ok(invocation) = table.find(&finished.id) {
                                    *invocation = finished;
                                }
                                Some(respond(invocation_response::Response::Finished(
                                    InvocationSessionCompletion {
                                        outcome: Some(
                                            invocation_session_completion::Outcome::Success(
                                                golem_schema::proto::golem::common::Empty {},
                                            ),
                                        ),
                                    },
                                )))
                            }),
                            futures::future::ready,
                        );
                        Box::pin(futures::StreamExt::chain(accepted, completion))
                    }
                }
            }
            NativeSessions::HoldUntilReleased => {
                log.tails.push_back(tail);
                let (release, released) = tokio::sync::oneshot::channel();
                log.releases.push_back(release);
                let answer = log.starts.last().map(succeeded_tool_session);
                Box::pin(futures::StreamExt::flatten(futures::stream::once(
                    async move {
                        let _ = released.await;
                        futures::stream::iter(answer.into_iter().flatten().map(Ok))
                    },
                )))
            }
            NativeSessions::RejectDeploymentRevision => {
                let error = golem_service_base::error::worker_executor::WorkerExecutorError::DeploymentRevisionMismatch {
                    expected: golem_common::model::deployment::DeploymentRevision::INITIAL,
                    actual: golem_common::model::deployment::DeploymentRevision::INITIAL
                        .next()
                        .unwrap(),
                };
                Box::pin(futures::stream::iter([Ok(
                    golem_api_grpc::proto::golem::worker::InvocationResponse {
                        response: Some(
                            golem_api_grpc::proto::golem::worker::invocation_response::Response::Rejected(
                                golem_api_grpc::proto::golem::worker::InvocationRejected {
                                    reason: golem_api_grpc::proto::golem::worker::InvocationRejectionReason::DeploymentRevisionMismatch as i32,
                                    error: error.to_string(),
                                    worker_error: Some(error.into()),
                                    ..Default::default()
                                },
                            ),
                        ),
                    },
                )]))
            }
        };
        log.opened.send_modify(|opened| *opened += 1);
        Ok(answer)
    }

    async fn control_export_stream(
        &self,
        _: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::DurableStreamAttachmentControlRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::ExportStreamControlResult>
    {
        self.durable_stream_controls.lock().unwrap().push(request);
        Ok(golem_api_grpc::proto::golem::workerexecutor::v1::ExportStreamControlResult::Applied)
    }

    async fn fork_stream_slot(
        &self,
        _: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotRequest,
    ) -> WorkerResult<
        golem_api_grpc::proto::golem::workerexecutor::v1::fork_stream_slot_response::Result,
    > {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            ForkStreamSlotRejection, fork_stream_slot_rejection, fork_stream_slot_response,
        };
        self.durable_stream_forks.lock().unwrap().push(request);
        Ok(self
            .durable_stream_fork_result
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| {
                fork_stream_slot_response::Result::Rejected(ForkStreamSlotRejection {
                    reason: fork_stream_slot_rejection::Reason::NotFound as i32,
                    ..Default::default()
                })
            }))
    }

    async fn append_to_stream_slot(
        &self,
        _: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotResponse>
    {
        self.native_sessions.lock().unwrap().appends.push(request);
        Ok(golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotResponse {
            result: Some(golem_api_grpc::proto::golem::workerexecutor::v1::append_to_stream_slot_response::Result::Accepted(Default::default())),
            stream_head_offset: Default::default(),
            stream_closed: Some(false),
            ..Default::default()
        })
    }

    async fn read_stream_slot(
        &self,
        _: &AgentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotRequest,
    ) -> WorkerResult<Option<golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess>>
    {
        self.durable_stream_read_requests
            .lock()
            .unwrap()
            .push(request);
        self.durable_stream_reads
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| {
                WorkerServiceError::Internal("no scripted durable stream read response".to_string())
            })
    }

    async fn deliver_card_transfer(
        &self,
        _: &AgentId,
        _: EnvironmentId,
        _: uuid::Uuid,
        _: golem_common::model::card::CardId,
        _: golem_common::model::card::StoredCard,
        _: AuthCtx,
    ) -> WorkerResult<()> {
        unimplemented!()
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
        unimplemented!()
    }
}

pub(crate) struct InvocationHarness {
    pub(crate) worker_service: Arc<WorkerService>,
    pub(crate) component_id: ComponentId,
    pub(crate) environment_id: EnvironmentId,
    pub(crate) account_id: AccountId,
    pub(crate) account_email: AccountEmail,
    pub(crate) file_reads: Arc<FileReadMock>,
    pub(crate) creates: Arc<CreateMock>,
    pub(crate) metadata: Arc<Mutex<HashMap<AgentId, AgentMetadataDto>>>,
    pub(crate) metadata_reads: Arc<Mutex<Vec<AgentId>>>,
    agent_ids: Arc<Mutex<Vec<AgentId>>>,
    pub(crate) targets: Arc<Mutex<Vec<RoutedTarget>>>,
    method_params: Arc<Mutex<Vec<Option<golem_common::model::agent::AgentMethodInput>>>>,
    durable_stream_controls: Arc<Mutex<Vec<
        golem_api_grpc::proto::golem::workerexecutor::v1::DurableStreamAttachmentControlRequest,
    >>>,
    durable_stream_forks: Arc<Mutex<Vec<
        golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotRequest,
    >>>,
    durable_stream_fork_result: Arc<Mutex<Option<
        golem_api_grpc::proto::golem::workerexecutor::v1::fork_stream_slot_response::Result,
    >>>,
    pub(crate) durable_stream_reads: Arc<Mutex<VecDeque<
        Option<golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess>,
    >>>,
    /// Each durable stream read request, in order.
    pub(crate) durable_stream_read_requests: Arc<Mutex<Vec<
        golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotRequest,
    >>>,
    pub(crate) durable_stream_creations: Arc<Mutex<VecDeque<
        golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess,
    >>>,
    pub(crate) contexts: Arc<Mutex<Vec<RecordedInvocationContext>>>,
    pub(crate) native_sessions: Arc<Mutex<NativeSessionLog>>,
    /// The invocations that the worker client knows, and the calls on them.
    pub(crate) invocations: Arc<Mutex<InvocationTable>>,
    pub(crate) agent_type: AgentTypeSchema,
    /// The type ID that the registry assigns to the harness's agent type.
    pub(crate) type_id: TypeId,
}

impl InvocationHarness {
    pub(crate) fn add_keyed_agent(&self, key: &golem_common::model::agent::AgentKey) -> AgentId {
        let agent_id = AgentId::keyed(self.environment_id, self.type_id, key);
        self.add_agent(
            agent_id,
            golem_common::model::agent::AgentOrigin::Keyed,
            Some(key),
        );
        agent_id
    }

    /// Makes the agent `agent_id` of the harness's agent type exist, as created with
    /// `origin`, and keyed by `key` when it is a keyed agent.
    pub(crate) fn add_agent(
        &self,
        agent_id: AgentId,
        origin: golem_common::model::agent::AgentOrigin,
        key: Option<&golem_common::model::agent::AgentKey>,
    ) {
        self.metadata.lock().unwrap().insert(
            agent_id,
            AgentMetadataDto {
                agent_id,
                owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
                agent_type_name: Some(self.agent_type.type_name.clone()),
                canonical_key: key.map(|key| key.to_string()),
                origin,
                constructor_parameters: key.map(|key| key.canonical_params().to_string()),
                environment_id: self.environment_id,
                created_by: self.account_id,
                env: Default::default(),
                config: vec![],
                status: golem_common::model::AgentStatus::Idle,
                underlying_status: None,
                component_revision: ComponentRevision::INITIAL,
                retry_count: 0,
                pending_invocation_count: 0,
                updates: vec![],
                created_at: golem_common::model::Timestamp::now_utc(),
                last_error: None,
                last_error_kind: None,
                component_size: 0,
                total_linear_memory_size: 0,
                exported_resource_instances: vec![],
                active_plugins: Default::default(),
                skipped_regions: vec![],
                deleted_regions: vec![],
                last_oplog_index: OplogIndex::INITIAL,
                fingerprint: AgentFingerprint::new(),
            },
        );
    }

    pub(crate) fn new(
        invocation_output: AgentInvocationOutput,
        constructor: AgentConstructorSchema,
        methods: Vec<golem_common::schema::AgentMethodSchema>,
    ) -> Self {
        Self::new_with_agent_mode(invocation_output, AgentMode::Durable, constructor, methods)
    }

    /// A harness whose agent type `mcp-agent` has one method `run` without parameters or
    /// output. Its invocations answer at once.
    pub(crate) fn with_run_method(agent_mode: AgentMode) -> Self {
        use golem_common::schema::{AgentMethodSchema, InputSchema, OutputSchema};
        Self::new_with_agent_mode(
            AgentInvocationOutput {
                result: golem_common::model::AgentInvocationResult::AgentInitialization,
                consumed_fuel: None,
                invocation_status: None,
                component_revision: None,
                agent_id: None,
                idempotency_key: None,
                oplog_index: None,
                agent_fingerprint: None,
                background_failure: None,
            },
            agent_mode,
            AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
            },
            vec![AgentMethodSchema {
                name: "run".to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
                output_schema: OutputSchema::Unit,
                http_endpoint: vec![],
                read_only: None,
            }],
        )
    }

    pub(crate) fn new_with_agent_mode(
        invocation_output: AgentInvocationOutput,
        agent_mode: AgentMode,
        constructor: AgentConstructorSchema,
        methods: Vec<golem_common::schema::AgentMethodSchema>,
    ) -> Self {
        let agent_type = AgentTypeSchema {
            kind: golem_common::schema::agent::AgentTypeKind::Regular,
            type_name: AgentTypeName("mcp-agent".to_string()),
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor,
            methods,
            dependencies: vec![],
            mode: agent_mode,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(golem_schema::Empty {}),
            config: vec![],
            a2a: None,
        };
        Self::with_agent_type(
            invocation_output,
            agent_type,
            ComponentId(Uuid::new_v4()),
            EnvironmentId(Uuid::new_v4()),
        )
    }

    /// A harness whose component `component_id` of the environment `environment_id`
    /// implements `agent_type` in the current deployment.
    pub(crate) fn with_agent_type(
        invocation_output: AgentInvocationOutput,
        agent_type: AgentTypeSchema,
        component_id: ComponentId,
        environment_id: EnvironmentId,
    ) -> Self {
        let account_id = AccountId(Uuid::new_v4());
        let account_email = golem_common::model::account::AccountEmail::new("mcp@golem");
        let component = Component {
            id: component_id,
            revision: ComponentRevision::INITIAL,
            environment_id,
            component_name: ComponentName("mcp-component".to_string()),
            hash: Hash::empty(),
            application_id: ApplicationId(Uuid::new_v4()),
            account_id,
            account_email: account_email.clone(),
            application_name: ApplicationName::try_from("test-app".to_string()).unwrap(),
            environment_name: EnvironmentName::try_from("test-env").unwrap(),
            component_size: 0,
            metadata: ComponentMetadata::from_parts(
                KnownExports::default(),
                vec![],
                vec![agent_type.clone()],
                BTreeMap::new(),
            ),
            created_at: Timestamp::now(),
            wasm_hash: Hash::empty(),
            package_metadata: None,
            object_store_key: String::new(),
        };
        let agent_ids = Arc::new(Mutex::new(Vec::new()));
        let targets = Arc::new(Mutex::new(Vec::new()));
        let metadata = Arc::new(Mutex::new(HashMap::new()));
        let metadata_reads = Arc::new(Mutex::new(Vec::new()));
        let prepared_agent_ids = Arc::new(Mutex::new(Vec::new()));
        let method_params = Arc::new(Mutex::new(Vec::new()));
        let durable_stream_controls = Arc::new(Mutex::new(Vec::new()));
        let durable_stream_forks = Arc::new(Mutex::new(Vec::new()));
        let durable_stream_fork_result = Arc::new(Mutex::new(None));
        let durable_stream_reads = Arc::new(Mutex::new(VecDeque::new()));
        let durable_stream_read_requests = Arc::new(Mutex::new(Vec::new()));
        let durable_stream_creations = Arc::new(Mutex::new(VecDeque::new()));
        let file_reads = Arc::new(FileReadMock::default());
        let creates = Arc::new(CreateMock::default());
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let invocations = Arc::new(Mutex::new(InvocationTable::default()));
        let native_sessions = Arc::new(Mutex::new(NativeSessionLog {
            mode: NativeSessions::Refuse,
            keys: Vec::new(),
            starts: Vec::new(),
            public_session_creation: None,
            appends: Vec::new(),
            tails: VecDeque::new(),
            releases: VecDeque::new(),
            opened: tokio::sync::watch::Sender::new(0),
        }));
        let worker_client = Arc::new(RecordingWorkerClient {
            component_id,
            agent_ids: agent_ids.clone(),
            targets: targets.clone(),
            metadata: metadata.clone(),
            metadata_reads: metadata_reads.clone(),
            prepared_agent_ids,
            method_params: method_params.clone(),
            durable_stream_controls: durable_stream_controls.clone(),
            durable_stream_forks: durable_stream_forks.clone(),
            durable_stream_fork_result: durable_stream_fork_result.clone(),
            durable_stream_reads: durable_stream_reads.clone(),
            durable_stream_read_requests: durable_stream_read_requests.clone(),
            durable_stream_creations: durable_stream_creations.clone(),
            contexts: contexts.clone(),
            invocation_output,
            file_reads: file_reads.clone(),
            creates: creates.clone(),
            native_sessions: native_sessions.clone(),
            invocations: invocations.clone(),
        });

        let type_id = TypeId::try_from(42u32).unwrap();
        let mut tool_state = crate::service::component::tests::tool_deployment_state(
            &component,
            "native",
            native_tool_definition(),
            [],
        );
        tool_state
            .registered_tools
            .values_mut()
            .next()
            .unwrap()
            .registration
            .source = golem_common::model::tool::ToolSource::Host {
            host_tool_id: "native".to_string().try_into().unwrap(),
            implementation_version: "1".to_string(),
        };
        let registry = Arc::new(HarnessRegistryService {
            environment_id,
            consumer: golem_common::model::environment::EnvironmentIdentity::from(&component),
            tool_state,
            native_tool_type_id: TypeId::try_from(43u32).unwrap(),
            registered: RegisteredAgentType {
                type_id,
                agent_type: agent_type.clone(),
                implemented_by: RegisteredAgentTypeImplementer {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    component_name: component.component_name.0.clone(),
                    account_id,
                    account_email: account_email.clone(),
                },
            },
        });

        Self {
            worker_service: Arc::new(WorkerService::new(
                Arc::new(StaticComponentService {
                    tool_state: crate::service::component::tests::tool_deployment_state(
                        &component,
                        "native",
                        native_tool_definition(),
                        [
                            golem_common::model::tool::ToolBindingOwner::ComponentBaseline {
                                component_id,
                            },
                        ],
                    ),
                    component,
                }),
                Arc::new(AllowAllAuthService),
                Arc::new(NoopLimitService),
                worker_client,
                Arc::new(AgentResolutionCache::new(
                    registry.clone(),
                    1,
                    Duration::from_secs(60),
                    Duration::from_secs(60),
                )),
                Arc::new(AgentTypeResolver::new(
                    registry,
                    1,
                    Duration::from_secs(60),
                    Duration::from_secs(60),
                )),
                "https://golem.test".parse().unwrap(),
                crate::service::worker::test_audit::test_audit(),
            )),
            component_id,
            environment_id,
            account_id,
            account_email,
            file_reads,
            creates,
            metadata,
            metadata_reads,
            agent_ids,
            method_params,
            durable_stream_controls,
            durable_stream_forks,
            durable_stream_fork_result,
            durable_stream_reads,
            durable_stream_read_requests,
            durable_stream_creations,
            contexts,
            native_sessions,
            invocations,
            agent_type,
            type_id,
            targets,
        }
    }

    /// An MCP deployment of `domain` at `revision` that exports the harness's agent type and,
    /// when `native` is set, one native tool of the harness's component.
    pub(crate) fn compiled_mcp(
        &self,
        domain: &str,
        revision: golem_common::model::deployment::DeploymentRevision,
        native: bool,
    ) -> golem_service_base::mcp::CompiledMcp {
        golem_service_base::mcp::CompiledMcp {
            account_id: self.account_id,
            account_email: self.account_email.clone(),
            application_name: ApplicationName::try_from("test-app".to_string()).unwrap(),
            environment_id: self.environment_id,
            environment_name: EnvironmentName::try_from("test-env").unwrap(),
            deployment_revision: revision,
            domain: golem_common::model::domain_registration::Domain(domain.to_string()),
            security_scheme_name: None,
            security_scheme: None,
            registered_agent_types: vec![golem_common::schema::RegisteredAgentTypeSchema {
                agent_type: self.agent_type.clone(),
                implemented_by: golem_common::model::agent::RegisteredAgentTypeImplementer {
                    component_id: self.component_id,
                    component_revision: ComponentRevision::INITIAL,
                    component_name: "mcp-component".to_string(),
                    account_id: self.account_id,
                    account_email: self.account_email.clone(),
                },
            }],
            tools: if native {
                vec![self.native_export()]
            } else {
                vec![]
            },
        }
    }

    /// The declaration `native`, without input or output streams.
    fn native_export(&self) -> golem_service_base::mcp::CompiledMcpToolExport {
        golem_service_base::mcp::native_tool::compile_native_tool_exports(
            "native".try_into().unwrap(),
            &native_tool_definition(),
            None,
            None,
        )
        .unwrap()
        .remove(0)
    }

    /// Answers the next invocation sessions as `mode` says.
    pub(crate) fn answer_native_sessions(&self, mode: NativeSessions) {
        self.native_sessions.lock().unwrap().mode = mode;
    }

    /// Waits until `count` invocation sessions were received.
    pub(crate) async fn native_sessions_opened(&self, count: usize) {
        let mut opened = self.native_sessions.lock().unwrap().opened.subscribe();
        tokio::time::timeout(
            Duration::from_secs(5),
            opened.wait_for(|opened| *opened >= count),
        )
        .await
        .expect("the native sessions open")
        .unwrap();
    }

    /// The idempotency keys of the invocation sessions received so far.
    pub(crate) fn native_session_keys(&self) -> Vec<Arc<str>> {
        self.native_sessions.lock().unwrap().keys.clone()
    }

    /// Lets the oldest session held until released answer with its successful tool result.
    pub(crate) fn release_native_session(&self) {
        let release = self
            .native_sessions
            .lock()
            .unwrap()
            .releases
            .pop_front()
            .expect("a native session held until released");
        let _ = release.send(());
    }

    /// The request stream of the oldest held session, after its start.
    pub(crate) fn take_native_session_tail(
        &self,
    ) -> crate::service::worker::InvocationRequestStream {
        self.native_sessions
            .lock()
            .unwrap()
            .tails
            .pop_front()
            .expect("a held native session")
    }

    pub(crate) fn recorded_agent_id(&self) -> AgentId {
        self.agent_ids.lock().unwrap()[0]
    }

    /// The target of the first invocation.
    pub(crate) fn recorded_target(&self) -> RoutedTarget {
        self.targets.lock().unwrap()[0].clone()
    }

    /// The constructor of the first invocation's target, and whether the target is the keyed
    /// agent of that constructor rather than an agent at a given ID.
    pub(crate) fn recorded_constructor(&self) -> (golem_common::model::agent::AgentKey, bool) {
        use golem_api_grpc::proto::golem::worker::agent_target::Target;
        let (target, constructor, _) = self.recorded_target().invoke_fields();
        match (target.target, constructor) {
            (Some(Target::Key(key)), None) => (key.try_into().unwrap(), true),
            (Some(Target::Id(_)), Some(constructor)) => (constructor.try_into().unwrap(), false),
            other => panic!("the target has no constructor: {other:?}"),
        }
    }

    pub(crate) fn recorded_method_inputs(
        &self,
    ) -> Vec<Option<golem_common::model::agent::AgentMethodInput>> {
        self.method_params.lock().unwrap().clone()
    }

    /// The native method parameters recorded for the first invocation.
    pub(crate) fn recorded_method_params(&self) -> golem_common::schema::SchemaValue {
        let golem_common::model::agent::AgentMethodInput::Native(input) =
            self.method_params.lock().unwrap()[0]
                .clone()
                .expect("method params were recorded")
        else {
            panic!("expected native MCP input")
        };
        input
            .decode(|_, _| Err("unexpected MCP stream".into()))
            .unwrap()
    }

    pub(crate) fn recorded_durable_stream_controls(
        &self,
    ) -> Vec<golem_api_grpc::proto::golem::workerexecutor::v1::DurableStreamAttachmentControlRequest>
    {
        self.durable_stream_controls.lock().unwrap().clone()
    }

    pub(crate) fn recorded_durable_stream_forks(
        &self,
    ) -> Vec<golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotRequest> {
        self.durable_stream_forks.lock().unwrap().clone()
    }

    pub(crate) fn script_durable_stream_fork_success(
        &self,
        success: golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotSuccess,
        reads: Vec<golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess>,
    ) {
        *self.durable_stream_fork_result.lock().unwrap() = Some(
            golem_api_grpc::proto::golem::workerexecutor::v1::fork_stream_slot_response::Result::Success(
                success,
            ),
        );
        self.durable_stream_reads
            .lock()
            .unwrap()
            .extend(reads.into_iter().map(Some));
    }

    pub(crate) fn script_durable_stream_reads(
        &self,
        reads: Vec<Option<golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess>>,
    ) {
        self.durable_stream_reads.lock().unwrap().extend(reads);
    }
}

/// The answers of an executor to the external-tool session `start` that succeeds without a
/// result value or byte streams: its acceptance, its result and its completion. The executor
/// names the agent that runs the tool `AgentId::from_parts(0, 20)`.
fn succeeded_tool_session(
    start: &golem_api_grpc::proto::golem::worker::InvocationStart,
) -> [golem_api_grpc::proto::golem::worker::InvocationResponse; 3] {
    use golem_api_grpc::proto::golem::worker::{
        InvocationAccepted, InvocationResponse, InvocationSessionCompletion,
        InvocationSessionResult, PublicExternalToolResult, PublicToolInvocationResult,
        invocation_response, invocation_session_completion, invocation_session_result,
        public_external_tool_result,
    };
    let invocation_id = Some(golem_schema::proto::golem::common::Uuid {
        high_bits: 0,
        low_bits: 1,
    });
    let agent_id = Some(AgentId::from_parts(0, 20).into());
    let tool = start.external_tool.clone().unwrap_or_default();
    [
        invocation_response::Response::Accepted(InvocationAccepted {
            agent_id,
            idempotency_key: invocation_id,
            tool_name: Some(tool.tool_name),
            command_path: tool.command_path,
            ..Default::default()
        }),
        invocation_response::Response::Result(InvocationSessionResult {
            agent_id,
            idempotency_key: invocation_id,
            result: Some(invocation_session_result::Result::ToolResult(
                PublicExternalToolResult {
                    result: Some(public_external_tool_result::Result::Success(
                        PublicToolInvocationResult { result: None },
                    )),
                },
            )),
            ..Default::default()
        }),
        invocation_response::Response::Finished(InvocationSessionCompletion {
            outcome: Some(invocation_session_completion::Outcome::Success(
                Default::default(),
            )),
        }),
    ]
    .map(|response| InvocationResponse {
        response: Some(response),
    })
}

/// The JSON-RPC messages of a streamed MCP response, which must have status 200.
pub(crate) async fn streamed_messages(response: poem::Response) -> Vec<serde_json::Value> {
    let status = response.status();
    let text = response.into_body().into_string().await.unwrap();
    assert_eq!(status, poem::http::StatusCode::OK, "{text}");
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}
