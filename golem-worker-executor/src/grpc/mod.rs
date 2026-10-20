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

mod invocation;
mod invocation_session;
pub(crate) mod stream_slots;

pub(crate) use invocation::{CanStartWorker, from_proto_invocation_context};
pub(crate) use invocation_session::{build_durable_streaming_request, decode_invocation_input};

use crate::durable_host::agent_monomorphization_context;
use crate::model::event::InternalWorkerEvent;
use crate::model::public_oplog::{
    PublicOplogPageLimits, PublicOplogSearchQuery, find_component_revision_at,
    get_public_oplog_entry, get_public_oplog_page, search_public_oplog_page,
};
use crate::model::{LastError, LookupResult};
use crate::services::events::Event;
use crate::services::rpc::DurableStreamRemoteError;
use crate::services::shard_manager::{RecoveryOutcome, ShardAssignmentChangedHook};
use crate::services::worker_activator::{
    DefaultWorkerActivator, LazyWorkerActivator, WorkerActivator,
};
use crate::services::worker_event::WorkerEventReceiver;
use crate::services::{
    All, HasActiveAgents, HasAll, HasComponentService, HasConfig, HasEvents, HasOplog,
    HasOplogService, HasPromiseService, HasRunningWorkerEnumerationService, HasShardManagerService,
    HasShardService, HasWorkerEnumerationService, HasWorkerService, UsesAllDeps,
};
use crate::worker::{
    ExportStreamControlResult as DomainExportResult, RetirementReason, Worker, WorkerUpdateMode,
    retired_by_assignment,
};
pub use crate::worker::{
    PERMISSION_CARD_INSTALL_RECIPIENT_MISMATCH, PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT,
};
use crate::workerctx::WorkerCtx;
use futures::Stream;
use futures::StreamExt;
use golem_api_grpc::proto::golem;
use golem_api_grpc::proto::golem::worker::{Cursor, InvocationRequest, UpdateMode};
use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_server::WorkerExecutor;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ActivatePluginRequest, ActivatePluginResponse, AppendToStreamSlotRequest,
    AppendToStreamSlotResponse, CancelInvocationRequest, CancelInvocationResponse,
    ConnectWorkerRequest, DeactivatePluginRequest, DeactivatePluginResponse, DeleteWorkerRequest,
    DeliverCardTransferRequest, DeliverCardTransferResponse, DurableStreamAttachmentControlRequest,
    DurableStreamAttachmentControlResponse, DurableStreamSegmentReadRequest,
    DurableStreamSegmentReadResponse, ForkStreamSlotRequest, ForkStreamSlotResponse,
    ForkWorkerRequest, ForkWorkerResponse, GetAgentWalletRequest, GetAgentWalletResponse,
    GetAgentWalletSuccess, GetFileContentsRequest, GetFileContentsResponse,
    GetFileSystemNodeRequest, GetFileSystemNodeResponse, GetOplogEntryRequest,
    GetOplogEntryResponse, GetOplogRequest, GetOplogResponse, GetRunningWorkersMetadataRequest,
    GetRunningWorkersMetadataResponse, GetWorkersMetadataRequest, GetWorkersMetadataResponse,
    ProcessOplogEntriesRequest, ProcessOplogEntriesResponse, ReadStreamSlotRequest,
    ReadStreamSlotResponse, ResolveRevertLastInvocationsRequest,
    ResolveRevertLastInvocationsResponse, RevertWorkerRequest, RevertWorkerResponse,
    SearchOplogRequest, SearchOplogResponse, UpdateWorkerRequest, UpdateWorkerResponse,
    deliver_card_transfer_response, durable_stream_attachment_control_response,
    durable_stream_segment_read_response, process_oplog_entries_response,
    resolve_revert_last_invocations_response,
};
use golem_common::base_model::durable_stream::{
    DurableStreamReadRequest, StreamAttachmentControlRequest,
};
use golem_common::metrics::api::{
    record_closed_grpc_api_active_stream, record_new_grpc_api_active_stream,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{
    AgentMode, InvocationFreshnessDisposition, ParsedAgentId, Principal,
};
use golem_common::model::card::{CardId, StoredCard, card_matches_agent_recipient};
use golem_common::model::component::{CanonicalFilePath, ComponentId, PluginPriority};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::filesystem::{FileByteSelection, FileReadError, validate_file_read_path};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::types::AgentMetadataForGuests;
use golem_common::model::oplog::{OplogErrorKind, OplogIndex};
use golem_common::model::protobuf::shard_epochs_from_proto;
use golem_common::model::protobuf::to_protobuf_resource_description;
use golem_common::model::worker::{
    AgentConfigEntryDto, AgentMetadataDto, ResolvedRevert, TypedAgentConfigEntry,
};
use golem_common::model::{
    AgentEvent, AgentFilter, AgentFingerprint, AgentId, AgentInvocation, AgentMetadata,
    AgentStatus, AgentStatusRecord, IdempotencyKey, OwnedAgentId, ScanCursor, ShardDeliveryOutcome,
    ShardEpoch, ShardId, ShardLeaseRevision, Timestamp,
};
use golem_common::{model as common_model, recorded_grpc_api_request};
use golem_service_base::clients::shard_manager::ExecutorEndpoint;
use golem_service_base::error::worker_executor::*;
use golem_service_base::grpc::{
    proto_agent_id_string, proto_idempotency_key_string, proto_promise_id_string,
};
use golem_service_base::model::FileReadResponse;
use golem_service_base::model::GetFileSystemNodeResult;
use golem_service_base::model::auth::AuthCtx;
use prost::Message;
use std::cmp::min;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tonic::{Request, Response, Status};
use tracing::info_span;
use tracing::{Instrument, info};
use wasmtime::Error;

/// This is the implementation of the Worker Executor gRPC API
pub struct WorkerExecutorImpl<
    Ctx: WorkerCtx,
    Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static,
> {
    /// Reference to all the initialized services
    services: Svcs,
    /// Holds the strong Arc to the worker activator so the Weak reference
    /// stored in LazyWorkerActivator remains valid while the gRPC server runs.
    _worker_activator: Arc<dyn WorkerActivator<Ctx>>,
    /// Same arrangement for the assignment-changed hook: the shard manager service holds a Weak
    /// to it (see `GrpcShardManagerService::assignment_changed_hook`); this is the strong one.
    _assignment_changed_hook: ShardAssignmentChangedHook,
    /// Admits `GetOplogEntry` reads, each of which holds one full oplog entry in memory.
    oplog_entry_reads: Arc<Semaphore>,
    ctx: PhantomData<Ctx>,
}

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static> Clone
    for WorkerExecutorImpl<Ctx, Svcs>
{
    fn clone(&self) -> Self {
        Self {
            services: self.services.clone(),
            _worker_activator: self._worker_activator.clone(),
            _assignment_changed_hook: self._assignment_changed_hook.clone(),
            oplog_entry_reads: self.oplog_entry_reads.clone(),
            ctx: PhantomData,
        }
    }
}

type ResponseResult<T> = Result<Response<T>, Status>;
type ResponseStream = WorkerEventStream;

/// The size of the chunks in which `GetOplogEntry` sends an encoded oplog entry.
const OPLOG_ENTRY_CHUNK_SIZE: usize = 4 * 1024 * 1024;

/// Splits an encoded oplog entry into `GetOplogEntry` chunk frames. The stream owns the encoded
/// entry and copies a chunk out of it only when the frame is polled. It also owns `admission`,
/// which it releases when it is dropped: after the last frame, or when the caller cancels.
fn oplog_entry_frames<A: Send + 'static>(
    encoded: Vec<u8>,
    chunk_size: usize,
    admission: A,
) -> impl Stream<Item = Result<GetOplogEntryResponse, Status>> + Send + 'static {
    use golem::workerexecutor::v1::get_oplog_entry_response::Result as Frame;
    let len = encoded.len();
    futures::stream::iter((0..len).step_by(chunk_size).map(move |start| {
        let _admission = &admission;
        let end = (start + chunk_size).min(len);
        Ok(GetOplogEntryResponse {
            result: Some(Frame::Chunk(encoded[start..end].to_vec())),
        })
    }))
}

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static>
    WorkerExecutorImpl<Ctx, Svcs>
{
    fn limit_invocation_context_stack_depth(
        &self,
        invocation_context: InvocationContextStack,
    ) -> InvocationContextStack {
        invocation_context.limit_depth(
            self.services
                .config()
                .limits
                .max_invocation_context_stack_depth,
        )
    }

    pub async fn new(
        services: Svcs,
        lazy_worker_activator: Arc<LazyWorkerActivator<Ctx>>,
        endpoint: ExecutorEndpoint,
    ) -> Result<Self, Error> {
        let worker_activator: Arc<dyn WorkerActivator<Ctx>> =
            Arc::new(DefaultWorkerActivator::new(services.clone()));

        lazy_worker_activator.set(worker_activator.clone());

        // A re-registration after `LeaseNotFound`, and a renewal that corrected the set, must
        // announce the new assignment exactly as this function and `assign_shards_internal` do.
        // The renewal loop cannot name `Ctx`, so it is handed this hook — installed before
        // `register`, which is what starts that loop.
        let hook_services = services.clone();
        let assignment_changed_hook: ShardAssignmentChangedHook = Arc::new(move || {
            let services = hook_services.clone();
            Box::pin(async move { Self::apply_shard_assignment_effects(&services).await })
        });

        let worker_executor = WorkerExecutorImpl {
            services: services.clone(),
            _worker_activator: worker_activator,
            _assignment_changed_hook: assignment_changed_hook.clone(),
            oplog_entry_reads: Arc::new(Semaphore::new(
                services.config().limits.max_concurrent_oplog_entry_reads,
            )),
            ctx: PhantomData,
        };

        info!(
            port = endpoint.port,
            advertised_ip = ?endpoint.advertised_ip,
            "Registering worker executor"
        );

        worker_executor
            .shard_manager_service()
            .set_assignment_changed_hook(&assignment_changed_hook);

        let pod_name = std::env::var_os("POD_NAME").map(|s| s.to_string_lossy().to_string());
        let shard_assignment = worker_executor
            .shard_manager_service()
            .register(endpoint, pod_name)
            .await?;

        info!(assignment = %shard_assignment, "Received initial shard assignment");

        match shard_assignment.revision {
            Some(revision) => worker_executor.shard_service().register(
                shard_assignment.number_of_shards,
                &shard_assignment.shard_epochs,
                shard_assignment.expires_at,
                revision,
            ),
            // The single-shard executor: no shard manager delivered this assignment, so there is
            // nothing to order it against.
            None => worker_executor.shard_service().install_unexpiring(
                shard_assignment.number_of_shards,
                &shard_assignment.shard_epochs,
            ),
        };

        // Deliberately fatal to startup, unlike the same failure on a running executor.
        //
        // This reads the running-worker recovery index, so a failure here means the executor does
        // not know which workers it is meant to resume. It refuses to start rather than serve with
        // an unknown recovery set, and the restart policy retries it - which costs nothing, because
        // an executor that has not started yet is holding no agents.
        //
        // That is the whole reason the same storage failure is *not* fatal once agents are running:
        // there, aborting would force every one of them to replay from oplog or snapshot, which is
        // far more expensive than stalling through a failover that resolves in tens of seconds.
        Self::apply_shard_assignment_effects(&worker_executor)
            .await
            .map_err(wasmtime::Error::from_anyhow)?;

        Ok(worker_executor)
    }

    /// Takes the agent's latest status record rather than its whole metadata, so the invoke path
    /// can hand over the status the resident agent already publishes instead of materialising an
    /// [`AgentMetadata`] around a copy of it.
    async fn ensure_not_failed(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        status: &AgentStatusRecord,
    ) -> Result<(), WorkerExecutorError> {
        Worker::<Ctx>::ensure_not_failed(self, owned_agent_id, agent_mode, status).await
    }

    /// The single ownership check behind every inbound `WorkerExecutor` RPC
    /// that names an agent. Every one of those is an ADMISSION decision — there
    /// is no remote fallback, rejecting is the only outcome — so this is where
    /// the self-fence goes.
    fn ensure_worker_belongs_to_this_executor(
        &self,
        agent_id: impl AsRef<AgentId>,
    ) -> Result<(), WorkerExecutorError> {
        self.shard_service().check_admission(agent_id.as_ref())
    }

    /// Limits of an oplog page that this executor returns to a remote caller. They keep the
    /// page below the gRPC message size limit; `GetOplogEntry` returns the omitted entries.
    fn oplog_query_limits(&self, requested_count: u64) -> PublicOplogPageLimits {
        let limits = &self.services.config().limits;
        PublicOplogPageLimits {
            count: min(requested_count as usize, limits.max_oplog_query_pages_size),
            max_bytes: limits.max_oplog_query_page_bytes,
            max_entry_bytes: limits.max_inline_oplog_entry_size,
        }
    }

    /// Rewrites the `OwnedAgentId` so that `environment_id` comes from the
    /// target component's metadata rather than from the caller-supplied
    /// request data. This ensures that shard routing, auth checks, and all
    /// downstream code use the component-authoritative environment.
    async fn canonicalize_owned_agent_id(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<OwnedAgentId, WorkerExecutorError> {
        let component = self
            .component_service()
            .get_metadata(owned_agent_id.component_id(), None)
            .await?;
        Ok(OwnedAgentId::new(
            component.environment_id,
            &owned_agent_id.agent_id,
        ))
    }

    /// Validate that the request carries a well-formed `auth_ctx` field.
    ///
    /// TODO: Now that `account_id` is resolved from the component owner
    /// (golemcloud/golem#3099), should we still require callers to send a
    /// valid `auth_ctx`? The value is no longer used for worker creation or
    /// resource attribution — but rejecting malformed requests early may
    /// still be desirable for protocol correctness?
    fn validate_auth_ctx(
        auth_ctx: &Option<golem_api_grpc::proto::golem::auth::AuthCtx>,
    ) -> Result<(), WorkerExecutorError> {
        let proto = auth_ctx
            .clone()
            .ok_or(WorkerExecutorError::invalid_request("auth_ctx not found"))?;
        let _: AuthCtx = proto.try_into().map_err(|e| {
            WorkerExecutorError::invalid_request(format!("failed converting auth_ctx: {e}"))
        })?;
        Ok(())
    }

    /// Checks whether a create-worker request carries the same per-worker override
    /// parameters that an already-persisted worker was created with. When this returns
    /// `true` the request is treated as an idempotent duplicate and execution falls
    /// through to `get_or_create_suspended` which handles the already-existing worker.
    ///
    /// All three fields store only per-worker overrides — agent-type defaults are
    /// applied at runtime and not stored. Direct equality is therefore used for all three.
    fn is_same_worker_creation_request(
        existing: &AgentMetadata,
        request_env: &[(String, String)],
        request_config: &[AgentConfigEntryDto],
    ) -> bool {
        // env — both sides hold only per-worker overrides; compare order-independently
        let existing_env: HashMap<&str, &str> = existing
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let request_env_map: HashMap<&str, &str> = request_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if existing_env != request_env_map {
            return false;
        }

        // config — both sides hold only per-worker overrides; compare path and value
        if existing.config.len() != request_config.len() {
            return false;
        }
        for (existing_entry, request_entry) in existing.config.iter().zip(request_config.iter()) {
            if existing_entry.path != request_entry.path {
                return false;
            }
            // Compare the existing entry's plain (schema-guided) JSON (the same
            // form the request DTO carries) against the requested value.
            let existing_json = golem_schema::schema::render::to_json_value(
                existing_entry.value.graph(),
                existing_entry.value.root_type(),
                existing_entry.value.value(),
            )
            .ok();
            if existing_json.as_ref() != Some(&request_entry.value.0) {
                return false;
            }
        }

        true
    }

    async fn create_worker_internal(
        &self,
        request: golem::workerexecutor::v1::CreateWorkerRequest,
        wait_until_loaded: bool,
    ) -> Result<AgentFingerprint, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        let owned_agent_id = self.canonicalize_owned_agent_id(&owned_agent_id).await?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        let env: Vec<(String, String)> = request
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let config = request
            .config
            .into_iter()
            .map(AgentConfigEntryDto::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| {
                WorkerExecutorError::invalid_request(format!(
                    "Failed parsing local agent config: {err}"
                ))
            })?;

        if !request.ignore_already_existing {
            if let Some(existing) = self.active_agents().try_get(&owned_agent_id).await {
                if !Self::is_same_worker_creation_request(
                    &existing.get_initial_worker_metadata(),
                    &env,
                    &config,
                ) {
                    return Err(WorkerExecutorError::worker_already_exists(
                        owned_agent_id.agent_id(),
                    ));
                }
            } else {
                let existing_worker = self.worker_service().get(&owned_agent_id).await?;
                if let Some(existing) = existing_worker
                    && !Self::is_same_worker_creation_request(
                        &existing.initial_worker_metadata,
                        &env,
                        &config,
                    )
                {
                    return Err(WorkerExecutorError::worker_already_exists(
                        owned_agent_id.agent_id(),
                    ));
                }
            }
        }

        let invocation_context = self.limit_invocation_context_stack_depth(
            from_proto_invocation_context(&request.invocation_context),
        );

        let worker = Worker::get_or_create_suspended(
            self,
            &owned_agent_id,
            Some(env),
            config,
            None,
            None,
            &invocation_context,
            principal,
        )
        .await?;

        let fingerprint = worker.get_initial_worker_metadata().fingerprint;

        if !wait_until_loaded {
            return Ok(fingerprint);
        }

        let mut subscription = self.events().subscribe();
        let start_attempt = Worker::start_if_needed(worker.clone()).await?;
        if let Some(start_attempt) = start_attempt {
            match subscription
                .wait_for(|event| match event {
                    Event::WorkerLoaded {
                        agent_id,
                        start_attempt: event_attempt,
                        result,
                    } if agent_id == &owned_agent_id.agent_id
                        && event_attempt == &start_attempt =>
                    {
                        Some(result.clone())
                    }
                    _ => None,
                })
                .await
            {
                Ok(Ok(())) => Ok(fingerprint),
                Ok(Err(e)) => Err(e),
                Err(RecvError::Closed) => {
                    Err(WorkerExecutorError::unknown("Events subscription closed"))
                }
                Err(RecvError::Lagged(_)) => Err(WorkerExecutorError::unknown(
                    "Worker executor is overloaded and could not wait for worker to load",
                )),
            }
        } else {
            Ok(fingerprint)
        }
    }

    async fn complete_promise_internal(
        &self,
        request: golem::workerexecutor::v1::CompletePromiseRequest,
    ) -> Result<golem::workerexecutor::v1::CompletePromiseSuccess, WorkerExecutorError> {
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let promise_id = request
            .promise_id
            .as_ref()
            .ok_or(WorkerExecutorError::invalid_request("promise_id not found"))?;

        let owned_agent_id = extract_owned_agent_id(
            &(&request, promise_id.clone()),
            |(_, r)| &r.agent_id,
            |(r, _)| &r.environment_id,
        )?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let data = request.data;

        let promise_id: common_model::PromiseId = promise_id
            .clone()
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;

        let completed = self.promise_service().complete(promise_id, data).await?;

        let success = golem::workerexecutor::v1::CompletePromiseSuccess { completed };

        Ok(success)
    }

    async fn delete_worker_internal(
        &self,
        request: DeleteWorkerRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        Worker::<Ctx>::delete(self, &owned_agent_id, principal).await
    }

    async fn control_durable_stream_attachment_internal(
        &self,
        request: DurableStreamAttachmentControlRequest,
    ) -> Result<
        durable_stream_attachment_control_response::Result,
        DurableStreamRemoteError<WorkerExecutorError>,
    > {
        let owned_agent_id = extract_owned_agent_id(
            &request,
            |request| &request.producer_agent_id,
            |request| &request.producer_environment_id,
        )?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        if !matches!(auth_ctx, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(WorkerExecutorError::invalid_request(
                "durable stream attachment control requires an authenticated internal caller",
            )
            .into());
        }
        if let Some(control) = request.export_control {
            if !matches!(auth_ctx, AuthCtx::System)
                || !request.payload.is_empty()
                || request.consumer_agent_id.is_some()
                || request.consumer_environment_id.is_some()
                || request.expected_consumer_fingerprint.is_some()
            {
                return Err(WorkerExecutorError::invalid_request(
                    "export stream control requires a system caller and no attachment fields",
                )
                .into());
            }
            let result =
                match Worker::<Ctx>::find_durable_stream_worker(self, &owned_agent_id).await? {
                    Some((worker, _response_lease)) => {
                        worker.control_export_stream(control.into()).await?
                    }
                    None => DomainExportResult::NotFound,
                };
            let result = golem::workerexecutor::v1::ExportStreamControlResult::from(result);
            return Ok(
                durable_stream_attachment_control_response::Result::ExportResult(result.into()),
            );
        }
        let control: StreamAttachmentControlRequest =
            golem_common::serialization::deserialize(&request.payload)
                .map_err(WorkerExecutorError::invalid_request)?;
        let consumer_agent_id: AgentId = request
            .consumer_agent_id
            .ok_or_else(|| WorkerExecutorError::invalid_request("consumer_agent_id not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        let consumer_environment_id: EnvironmentId = request
            .consumer_environment_id
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request("consumer_environment_id not found")
            })?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        let expected_consumer_fingerprint = AgentFingerprint(
            request
                .expected_consumer_fingerprint
                .ok_or_else(|| {
                    WorkerExecutorError::invalid_request("expected_consumer_fingerprint not found")
                })?
                .into(),
        );
        let key = control.operation.key();
        let target_matches = if control.operation.targets_consumer() {
            key.consumer_environment_id == owned_agent_id.environment_id
                && key.consumer == owned_agent_id.agent_id
        } else {
            key.producer_environment_id == owned_agent_id.environment_id
                && key.producer == owned_agent_id.agent_id
        };
        if !target_matches
            || key.consumer != consumer_agent_id
            || control.operation.key().consumer_environment_id != consumer_environment_id
            || key.expected_consumer_fingerprint != expected_consumer_fingerprint
        {
            return Err(WorkerExecutorError::invalid_request(
                "durable stream attachment target does not match the routed worker",
            )
            .into());
        }
        let (worker, _response_lease) =
            Worker::<Ctx>::find_durable_stream_worker(self, &owned_agent_id)
                .await?
                .ok_or_else(|| WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()))?;
        // A producer that is being deleted is unavailable rather than failed: the caller retries
        // until the deletion either finishes (the producer is then not found, which completes a
        // consumer-side finalization) or fails and leaves the producer resident again. A consumer
        // that is being deleted no longer accepts overlays; its own deletion settles its topology.
        let targets_consumer = control.operation.targets_consumer();
        let deleting = |message: &str| {
            if targets_consumer {
                DurableStreamRemoteError::Other(WorkerExecutorError::invalid_request(message))
            } else {
                DurableStreamRemoteError::Unavailable
            }
        };
        let scope = crate::worker::tasks::TaskScope::default();
        scope.bind(&worker.tasks).map_err(deleting)?;
        scope
            .run(worker.control_durable_stream_attachment(control))
            .await
            .ok_or_else(|| deleting("Worker is being deleted"))?
            .map(durable_stream_attachment_control_response::Result::Replayed)
    }

    async fn read_durable_stream_segment_internal(
        &self,
        request: DurableStreamSegmentReadRequest,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<WorkerExecutorError>> {
        let owned_agent_id = extract_owned_agent_id(
            &request,
            |request| &request.producer_agent_id,
            |request| &request.producer_environment_id,
        )?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        if !matches!(auth_ctx, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(WorkerExecutorError::invalid_request(
                "durable stream segment reads require an authenticated internal caller",
            )
            .into());
        }
        let read: DurableStreamReadRequest =
            golem_common::serialization::deserialize(&request.payload)
                .map_err(WorkerExecutorError::invalid_request)?;
        match &read {
            DurableStreamReadRequest::AttachedConsumer(read) => {
                let consumer_agent_id: AgentId = request
                    .consumer_agent_id
                    .ok_or_else(|| {
                        WorkerExecutorError::invalid_request("consumer_agent_id not found")
                    })?
                    .try_into()
                    .map_err(WorkerExecutorError::invalid_request)?;
                let consumer_environment_id: EnvironmentId = request
                    .consumer_environment_id
                    .ok_or_else(|| {
                        WorkerExecutorError::invalid_request("consumer_environment_id not found")
                    })?
                    .try_into()
                    .map_err(WorkerExecutorError::invalid_request)?;
                let expected_consumer_fingerprint = AgentFingerprint(
                    request
                        .expected_consumer_fingerprint
                        .ok_or_else(|| {
                            WorkerExecutorError::invalid_request(
                                "expected_consumer_fingerprint not found",
                            )
                        })?
                        .into(),
                );
                let key = &read.attachment;
                if key.producer_environment_id != owned_agent_id.environment_id
                    || key.producer != owned_agent_id.agent_id
                    || key.consumer != consumer_agent_id
                    || key.consumer_environment_id != consumer_environment_id
                    || key.expected_consumer_fingerprint != expected_consumer_fingerprint
                {
                    return Err(WorkerExecutorError::invalid_request(
                        "durable stream segment target does not match its producer or consumer",
                    )
                    .into());
                }
            }
            DurableStreamReadRequest::AuthorizedExport(read) => {
                auth_ctx
                    .authorize_system_only("read authorized durable stream export")
                    .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
                if request.consumer_agent_id.is_some()
                    || request.consumer_environment_id.is_some()
                    || request.expected_consumer_fingerprint.is_some()
                {
                    return Err(WorkerExecutorError::invalid_request(
                        "authorized durable stream exports must not carry consumer attachment identity",
                    ).into());
                }
                if read.handle.producer_environment_id != owned_agent_id.environment_id
                    || read.handle.producer != owned_agent_id.agent_id
                {
                    return Err(WorkerExecutorError::invalid_request(
                        "durable stream handle target does not match the routed producer",
                    )
                    .into());
                }
            }
        }
        let (worker, _response_lease) =
            Worker::<Ctx>::find_durable_stream_worker(self, &owned_agent_id)
                .await?
                .ok_or_else(|| WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()))?;
        match read {
            DurableStreamReadRequest::AttachedConsumer(read) => {
                let events = worker.read_durable_stream_segment(*read).await?;
                golem_common::serialization::serialize(&events)
                    .map_err(WorkerExecutorError::runtime)
                    .map_err(Into::into)
            }
            DurableStreamReadRequest::AuthorizedExport(read) => {
                worker.read_durable_stream_by_handle(*read).await
            }
        }
    }

    async fn stream_slot_worker(
        &self,
        owned_agent_id: &OwnedAgentId,
        auth_ctx: Option<golem::auth::AuthCtx>,
    ) -> Result<
        (
            Arc<Worker<Ctx>>,
            Option<Arc<crate::worker::EphemeralResponseLease>>,
        ),
        DurableStreamRemoteError<WorkerExecutorError>,
    > {
        self.ensure_worker_belongs_to_this_executor(owned_agent_id)?;
        let auth_ctx: AuthCtx = auth_ctx
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth_ctx
            .authorize_system_only("access authorized Durable Streams slot")
            .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
        Worker::<Ctx>::find_durable_stream_worker(self, owned_agent_id)
            .await?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()))
            .map_err(Into::into)
    }

    async fn create_stream_session_internal(
        &self,
        request: golem::workerexecutor::v1::CreateStreamSessionRequest,
    ) -> Result<golem::workerexecutor::v1::CreateStreamSessionSuccess, WorkerExecutorError> {
        let public_session_id = request.public_session_id;
        golem_common::model::invocation_session_public::validate_durable_stream_session_id(
            &public_session_id,
        )
        .map_err(WorkerExecutorError::invalid_request)?;
        let expiry_policy = stream_slots::expiry_policy_from_proto(request.expiry_policy)?;
        let creation_intent = stream_slots::creation_intent_from_proto(request.creation_intent)?;
        let mut request = request
            .invocation
            .ok_or_else(|| WorkerExecutorError::invalid_request("invocation not found"))?;
        let auth: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth.authorize_system_only("create authorized Durable Streams session")
            .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
        let id = extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&id)?;
        let (worker, _response_lease) =
            match self.get_or_create_pending_for_lookup(&request).await? {
                Some(worker) => worker,
                None => {
                    self.get_or_create_pending_with_freshness(
                        &request,
                        InvocationFreshnessDisposition::MayExist,
                    )
                    .await?
                }
            };
        let admission = worker
            .begin_stream_session_creation(public_session_id, expiry_policy, creation_intent)
            .await?;
        let key = admission.invocation_key().clone();
        request.idempotency_key = Some(key.clone().into());
        let revision = worker.stream_session_revision(&key).await?;
        let component = worker
            .component_service()
            .get_metadata(worker.component_id(), Some(revision))
            .await?;
        let method_name = request
            .method_name
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("method_name not found"))?;
        let proto_input = request
            .input
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("input not found"))?;
        let input_len = proto_input.encoded_len();
        let input =
            decode_invocation_input(proto_input).map_err(WorkerExecutorError::invalid_request)?;
        let parsed = ParsedAgentId::parse(&worker.agent_id().agent_id, &component.metadata)
            .map_err(WorkerExecutorError::invalid_request)?;
        if !crate::worker::invocation::validate_agent_method_invocation(
            &component.metadata,
            Some(&parsed),
            &method_name,
            &input,
        )? {
            return Err(WorkerExecutorError::invalid_request(
                "Durable Streams requires a streaming method",
            ));
        }
        request.attempt_id = Some(uuid::Uuid::new_v4().into());
        request.expected_callee_fingerprint =
            Some(worker.get_initial_worker_metadata().fingerprint.0.into());
        let invocation = AgentInvocation::AgentMethod {
            idempotency_key: key.clone(),
            method_name,
            input,
            invocation_context: from_proto_invocation_context(&request.context)
                .limit_depth(worker.config().limits.max_invocation_context_stack_depth),
            principal: request.principal(),
            scope_card: request
                .scope_card
                .clone()
                .map(TryInto::try_into)
                .transpose()
                .map_err(WorkerExecutorError::permission_denied)?,
        };
        let (committed, _receipt) = tokio::sync::oneshot::channel();
        let domain_request = build_durable_streaming_request(
            &request,
            &component.metadata,
            revision,
            worker.get_initial_worker_metadata().fingerprint,
            invocation,
            input_len,
            committed,
            worker
                .config()
                .limits
                .live_stream_event_broadcast_capacity
                .get(),
        )?;
        let result = worker
            .create_stream_session(domain_request, admission)
            .await?;
        Ok(result.into())
    }

    async fn fork_worker_internal(
        &self,
        request: ForkWorkerRequest,
    ) -> Result<ForkWorkerResponse, WorkerExecutorError> {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .ok_or(WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;

        let account_id_proto = request
            .component_owner_account_id
            .ok_or(WorkerExecutorError::invalid_request("account_id not found"))?;

        let account_id: AccountId = account_id_proto.try_into().map_err(|e| {
            WorkerExecutorError::invalid_request(format!("Invalid account id: {e}"))
        })?;

        let environment_id_proto = request
            .environment_id
            .ok_or(WorkerExecutorError::invalid_request("project_id not found"))?;
        let environment_id: EnvironmentId = environment_id_proto
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;

        let target_agent_id_proto = request
            .target_agent_id
            .clone()
            .ok_or(WorkerExecutorError::invalid_request("agent_id not found"))?;

        let target_agent_id: AgentId = target_agent_id_proto
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;

        let owned_target_agent_id = OwnedAgentId::new(environment_id, &target_agent_id);

        let source_agent_id_proto = request
            .source_agent_id
            .clone()
            .ok_or(WorkerExecutorError::invalid_request("agent_id not found"))?;

        let source_agent_id: AgentId = source_agent_id_proto
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;

        let owned_source_agent_id = OwnedAgentId::new(environment_id, &source_agent_id);

        self.services
            .worker_fork_service()
            .fork(
                account_id,
                &owned_source_agent_id,
                &owned_target_agent_id.agent_id,
                OplogIndex::from_u64(request.oplog_index_cutoff),
                &auth_ctx,
            )
            .await?;

        Ok(ForkWorkerResponse {
            result: Some(
                golem::workerexecutor::v1::fork_worker_response::Result::Success(
                    golem_schema::proto::golem::common::Empty {},
                ),
            ),
        })
    }

    async fn revert_worker_internal(
        &self,
        request: RevertWorkerRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        let resolved_revert = request.resolved_revert.map(|resolved| ResolvedRevert {
            last_oplog_index: OplogIndex::from_u64(resolved.last_oplog_index),
            observed_oplog_index: OplogIndex::from_u64(resolved.observed_oplog_index),
        });

        let target = request
            .target
            .ok_or(WorkerExecutorError::invalid_request("target not found"))?;

        let target = target
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;

        Worker::<Ctx>::revert(self, &owned_agent_id, target, resolved_revert, principal).await
    }

    async fn resolve_revert_last_invocations_internal(
        &self,
        request: ResolveRevertLastInvocationsRequest,
    ) -> Result<ResolvedRevert, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        Worker::<Ctx>::resolve_revert_last_invocations(
            self,
            &owned_agent_id,
            request.number_of_invocations,
        )
        .await
    }

    async fn cancel_invocation_internal(
        &self,
        request: CancelInvocationRequest,
    ) -> Result<bool, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        let idempotency_key = request
            .idempotency_key
            .ok_or(WorkerExecutorError::invalid_request(
                "idempotency_key not found",
            ))?
            .into();

        let metadata = Worker::<Ctx>::get_latest_metadata(&self.services, &owned_agent_id)
            .await?
            .ok_or(WorkerExecutorError::worker_not_found(
                owned_agent_id.agent_id(),
            ))?;

        let status = &metadata.last_known_status;
        if status
            .pending_invocations
            .iter()
            .any(|invocation| invocation.idempotency_key() == Some(&idempotency_key))
        {
            let worker = Worker::get_or_create_suspended(
                self,
                &owned_agent_id,
                None,
                Vec::new(),
                None,
                None,
                &InvocationContextStack::fresh(),
                principal,
            )
            .await?;
            worker.cancel_invocation(idempotency_key).await?;
            Ok(true)
        } else if status.invocation_results.contains_key(&idempotency_key) {
            Ok(false)
        } else if status.current_idempotency_key.as_ref() == Some(&idempotency_key)
            || status.invocation_results.is_exact_complete()
            || !status.invocation_results.might_contain(&idempotency_key)
        {
            Err(WorkerExecutorError::invalid_request("Invocation not found"))
        } else {
            let worker = Worker::get_or_create_suspended(
                self,
                &owned_agent_id,
                None,
                Vec::new(),
                None,
                None,
                &InvocationContextStack::fresh(),
                principal,
            )
            .await?;
            match worker.lookup_invocation_result(&idempotency_key).await {
                LookupResult::Complete(_) | LookupResult::Interrupted => Ok(false),
                LookupResult::Pending => {
                    let status = worker.get_last_known_status().await;
                    if status
                        .pending_invocations
                        .iter()
                        .any(|invocation| invocation.idempotency_key() == Some(&idempotency_key))
                    {
                        worker.cancel_invocation(idempotency_key).await?;
                        Ok(true)
                    } else {
                        Err(WorkerExecutorError::invalid_request("Invocation not found"))
                    }
                }
                LookupResult::New => {
                    Err(WorkerExecutorError::invalid_request("Invocation not found"))
                }
            }
        }
    }

    async fn interrupt_worker_internal(
        &self,
        request: golem::workerexecutor::v1::InterruptWorkerRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        Worker::<Ctx>::interrupt(
            self,
            &owned_agent_id,
            request.recover_immediately,
            principal,
        )
        .await
    }

    async fn resume_worker_internal(
        &self,
        request: golem::workerexecutor::v1::ResumeWorkerRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        let force_resume = request.force.unwrap_or(false);

        Worker::<Ctx>::resume(self, &owned_agent_id, force_resume, principal).await
    }

    async fn get_or_create<Req: CanStartWorker>(
        &self,
        request: &Req,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError> {
        let agent_id = request.agent_id()?;
        if golem_common::model::agent::OwnerKind::is_reserved_instance_name(&agent_id.agent_id) {
            self.ensure_worker_belongs_to_this_executor(&agent_id)?;
            let worker = Worker::get_exact_existing_suspended(
                self,
                &OwnedAgentId::new(request.environment_id()?, &agent_id),
                request.principal(),
            )
            .await?;
            Worker::start_if_needed(worker.clone()).await?;
            return Ok(worker);
        }
        self.get_or_create_with_freshness(request, InvocationFreshnessDisposition::MayExist)
            .await
    }

    async fn get_or_create_with_freshness<Req: CanStartWorker>(
        &self,
        request: &Req,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError> {
        async {
            let (worker, _response_lease) = self
                .get_or_create_pending_with_freshness(request, freshness_disposition)
                .await?;
            Worker::start_if_needed(worker.clone()).await?;
            Ok(worker)
        }
        .instrument(info_span!("get_or_create_worker"))
        .await
    }

    async fn get_or_create_pending_for_lookup<Req: CanStartWorker>(
        &self,
        request: &Req,
    ) -> Result<
        Option<(
            Arc<Worker<Ctx>>,
            Option<Arc<crate::worker::EphemeralResponseLease>>,
        )>,
        WorkerExecutorError,
    > {
        let agent_id = request.agent_id()?;
        let environment_id = request.environment_id()?;
        if golem_common::model::agent::OwnerKind::is_reserved_instance_name(&agent_id.agent_id) {
            self.ensure_worker_belongs_to_this_executor(&agent_id)?;
            let owner = OwnedAgentId::new(environment_id, &agent_id);
            if Worker::<Ctx>::get_latest_metadata(self, &owner)
                .await?
                .is_none()
            {
                return Ok(None);
            }
            return Worker::get_exact_existing_suspended_for_response(
                self,
                &owner,
                request.principal(),
            )
            .await
            .map(Some);
        }

        let owned_agent_id = self
            .canonicalize_owned_agent_id(&OwnedAgentId::new(environment_id, &agent_id))
            .await?;
        self.ensure_worker_belongs_to_this_executor(&agent_id)?;

        let component = self
            .component_service()
            .get_metadata(agent_id.component_id, None)
            .await?;
        let is_ephemeral =
            ParsedAgentId::parse(&owned_agent_id.agent_id.agent_id, &component.metadata)
                .ok()
                .and_then(|parsed_agent_id| {
                    component
                        .metadata
                        .find_agent_type_by_name_ref(&parsed_agent_id.agent_type)
                })
                .is_some_and(|agent_type| agent_type.mode == AgentMode::Ephemeral);
        if is_ephemeral
            && Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id)
                .await?
                .is_none()
        {
            return Ok(None);
        }

        let invocation_context = request
            .maybe_invocation_context()
            .unwrap_or_else(InvocationContextStack::fresh);
        let invocation_context = self.limit_invocation_context_stack_depth(invocation_context);

        // Lookup must be able to observe the current idempotency state even while the
        // invocation is still retrying and has transient error entries in the oplog.
        Worker::get_or_create_suspended_for_response(
            self,
            &owned_agent_id,
            request.env(),
            request.config()?,
            None,
            request.parent(),
            &invocation_context,
            request.principal(),
            InvocationFreshnessDisposition::MayExist,
        )
        .await
        .map(Some)
    }

    async fn get_or_create_pending_with_freshness<Req: CanStartWorker>(
        &self,
        request: &Req,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<
        (
            Arc<Worker<Ctx>>,
            Option<Arc<crate::worker::EphemeralResponseLease>>,
        ),
        WorkerExecutorError,
    > {
        let agent_id = request.agent_id()?;
        let environment_id = request.environment_id()?;

        let owned_agent_id = self
            .canonicalize_owned_agent_id(&OwnedAgentId::new(environment_id, &agent_id))
            .await?;
        self.ensure_worker_belongs_to_this_executor(&agent_id)?;

        // This runs on every invocation. For a resident agent, read the status the worker already
        // publishes; only an agent that is not resident has its record materialised (from the
        // cache and the oplog), which is the same cold path as before.
        let failure_check = if freshness_disposition == InvocationFreshnessDisposition::KnownFresh {
            None
        } else if let Some(worker) = self.active_agents().try_get(&owned_agent_id).await {
            if worker.pending_startup_attempt().is_some() {
                None
            } else {
                Some((worker.agent_mode(), worker.get_last_known_status().await))
            }
        } else {
            Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id)
                .await?
                .map(|metadata| (metadata.agent_mode, Arc::new(metadata.last_known_status)))
        };

        if let Some((agent_mode, status)) = &failure_check
            && *agent_mode != AgentMode::Ephemeral
        {
            self.ensure_not_failed(&owned_agent_id, *agent_mode, status)
                .await?;
        }

        let invocation_context = request
            .maybe_invocation_context()
            .unwrap_or_else(InvocationContextStack::fresh);
        let invocation_context = self.limit_invocation_context_stack_depth(invocation_context);

        Worker::get_or_create_suspended_for_response(
            self,
            &owned_agent_id,
            request.env(),
            request.config()?,
            None,
            request.parent(),
            &invocation_context,
            request.principal(),
            freshness_disposition,
        )
        .await
    }

    async fn revoke_shards_internal(
        &self,
        request: golem::workerexecutor::v1::RevokeShardsRequest,
    ) -> Result<(), WorkerExecutorError> {
        let proto_shard_ids = request.shard_ids;

        let shard_ids = proto_shard_ids.into_iter().map(ShardId::from).collect();
        let revision = ShardLeaseRevision::from_wire(&request.incarnation_id, request.revision)
            .map_err(|error| {
                WorkerExecutorError::invalid_request(format!("RevokeShardsRequest.{error}"))
            })?;

        match self.shard_service().revoke_shards(&shard_ids, revision)? {
            ShardDeliveryOutcome::Applied { .. } => {}
            ShardDeliveryOutcome::Stale { delivered, applied } => {
                // A newer delivery has already been applied and its set is the
                // authority; taking shards out of it would be acting on stale news.
                tracing::warn!(
                    %delivered,
                    %applied,
                    "Ignoring a RevokeShards older than the last delivery applied"
                );
                return Ok(());
            }
            ShardDeliveryOutcome::FromAnotherManager { delivered, applied } => {
                self.renew_after_a_push_from_another_manager("RevokeShards", delivered, applied);
                return Ok(());
            }
        }

        // Given up, not restarted: a restart in place would reopen each agent's oplog with the
        // epoch this executor no longer holds. They are dropped from here and recovered by the
        // shards' new owners.
        let shard_service = self.shard_service();
        self.active_agents()
            .give_up_matching(
                |agent_id| shard_service.check_worker(agent_id).is_err(),
                RetirementReason::ShardRevoked,
            )
            .await;

        Ok(())
    }

    /// Full replace: the request carries this executor's complete shard set
    /// with epochs and the cluster's shard count. Anything absent from the
    /// set is dropped, and any agent whose shard went away is given up.
    async fn assign_shards_internal(
        &self,
        request: golem::workerexecutor::v1::AssignShardsRequest,
    ) -> Result<(), WorkerExecutorError> {
        let shard_epochs: HashMap<ShardId, ShardEpoch> =
            shard_epochs_from_proto(request.shard_epochs)
                .map_err(WorkerExecutorError::invalid_request)?;

        let number_of_shards: usize = request
            .number_of_shards
            .try_into()
            .map_err(|_| WorkerExecutorError::invalid_request("Invalid number of shards"))?;

        // `ShardId::from_agent_id` divides by it.
        if number_of_shards == 0 {
            return Err(WorkerExecutorError::invalid_request(
                "AssignShardsRequest.number_of_shards must not be 0",
            ));
        }

        let revision = ShardLeaseRevision::from_wire(&request.incarnation_id, request.revision)
            .map_err(|error| {
                WorkerExecutorError::invalid_request(format!("AssignShardsRequest.{error}"))
            })?;
        match self
            .shard_service()
            .assign_shards(number_of_shards, &shard_epochs, revision)?
        {
            ShardDeliveryOutcome::Applied { .. } => {}
            ShardDeliveryOutcome::Stale { delivered, applied } => {
                // Crossed on the network with a newer delivery, which has already
                // been applied; applying this one would put the older set back.
                tracing::warn!(
                    %delivered,
                    %applied,
                    "Ignoring an AssignShards push older than the last delivery applied"
                );
                return Ok(());
            }
            ShardDeliveryOutcome::FromAnotherManager { delivered, applied } => {
                self.renew_after_a_push_from_another_manager("AssignShards", delivered, applied);
                return Ok(());
            }
        }

        Self::apply_shard_assignment_effects(self).await?;
        Ok(())
    }

    /// A push from a shard manager process this executor does not follow is either a deposed
    /// manager still sending, or a new one this executor has not heard a reply from yet. The
    /// push cannot say which, so it is ignored either way and the renewal asks: its answer names
    /// the process in charge and carries that process's set.
    fn renew_after_a_push_from_another_manager(
        &self,
        push: &'static str,
        delivered: ShardLeaseRevision,
        applied: ShardLeaseRevision,
    ) {
        tracing::warn!(
            push,
            %delivered,
            %applied,
            "Ignoring a push from a shard manager process other than the one followed; renewing the lease to hear from the one in charge"
        );
        self.shard_manager_service().renew_now();
    }

    /// The one receipt path for a delivered shard set, whichever way it came:
    /// a registration, an `AssignShards` push, or a renewal reply that
    /// corrected the set. Sweeps the agents whose shard went away or came back
    /// at a higher epoch, then hands
    /// the executor the new set to recover agents for. The sweep runs for
    /// every path, because a renewal can narrow the set as well as widen it:
    /// a path without it would leave agents running on shards this executor
    /// no longer owns. The recovery runs only under a live lease: a fenced
    /// executor starts nothing, so a push that lands after the local lease
    /// lapsed - the first one after a manager outage does - reports the
    /// recovery deferred, and the grant that revives the lease runs it.
    ///
    /// The owed-recovery ticket is taken here, before anything runs, and handed
    /// back only after a recovery ran, so the startup registration and the push
    /// cannot disagree about it and a grant that revives the lease meanwhile
    /// cannot find nothing owed. An error keeps it owed, which is what a retry
    /// needs, and an attempt that completes after a newer delivery deferred its
    /// own does not retire that one. One run more than needed is idempotent.
    pub(crate) async fn apply_shard_assignment_effects<T>(
        this: &T,
    ) -> Result<RecoveryOutcome, anyhow::Error>
    where
        T: HasAll<Ctx> + Send + Sync + 'static,
    {
        let ticket = this.shard_manager_service().recovery_deferred();
        // Membership and epochs, never the lease: a lapsed lease must not give up every running
        // agent - a lapsed lease refuses new work and leaves running work alone.
        //
        // Given up rather than restarted: a narrowing delivery means these shards have another
        // owner now, and a restart in place would reopen their oplogs at the stale epoch. A
        // delivery that raises the epoch of a shard this executor kept means the shard left and
        // came back, so another executor may have written to its agents. Those are given up the
        // same way, and the recovery below or their next invocation reopens them at the new epoch.
        //
        // The epochs come from one snapshot and the assignment from one read, both taken just
        // before the sweep selects. An agent created after the snapshot read its epoch from the
        // delivered assignment, so only membership applies to it. An agent given up and reopened
        // at the new epoch between the snapshot and the selection is given up once more, which
        // the same reopen repairs.
        let held_epochs: HashMap<AgentId, Option<ShardEpoch>> = this
            .active_agents()
            .snapshot()
            .await
            .into_iter()
            .map(|(agent_id, worker)| (agent_id, worker.oplog().shard_epoch()))
            .collect();
        let assignment = this.shard_service().try_get_current_assignment();
        this.active_agents()
            .give_up_matching(
                |agent_id| {
                    retired_by_assignment(
                        assignment.as_ref(),
                        agent_id,
                        held_epochs.get(agent_id).copied().flatten(),
                    )
                },
                RetirementReason::ShardNotAssigned,
            )
            .await;

        if !this.shard_service().is_ready() {
            tracing::info!(
                "Shard lease has lapsed; agents for the delivered set are recovered once it is renewed"
            );
            return Ok(RecoveryOutcome::DeferredUntilLeaseIsLive);
        }
        Ctx::on_shard_assignment_changed(this).await?;
        this.shard_manager_service().recovery_succeeded(ticket);
        Ok(RecoveryOutcome::Recovered)
    }

    async fn get_agent_metadata_internal(
        &self,
        request: golem::workerexecutor::v1::GetAgentMetadataRequest,
    ) -> Result<golem::worker::AgentMetadata, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        let owned_agent_id = self.canonicalize_owned_agent_id(&owned_agent_id).await?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let metadata = Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id)
            .await?
            .ok_or(WorkerExecutorError::worker_not_found(
                owned_agent_id.agent_id(),
            ))?;

        let last_error_and_retry_count = Ctx::get_last_error_and_retry_count(
            self,
            &owned_agent_id,
            metadata.agent_mode,
            &metadata.last_known_status,
        )
        .await;

        Self::create_proto_metadata(metadata, last_error_and_retry_count)
    }

    async fn get_running_workers_metadata_internal(
        &self,
        request: GetRunningWorkersMetadataRequest,
    ) -> Result<Vec<golem::worker::AgentMetadata>, WorkerExecutorError> {
        let component_id: ComponentId = request
            .component_id
            .and_then(|t| t.try_into().ok())
            .ok_or(WorkerExecutorError::invalid_request("Invalid component id"))?;

        let filter: Option<AgentFilter> = match request.filter {
            Some(f) => Some(f.try_into().map_err(WorkerExecutorError::invalid_request)?),
            _ => None,
        };

        let workers = self
            .running_worker_enumeration_service()
            .get(&component_id, filter)
            .await?;

        let result: Vec<golem::worker::AgentMetadata> = workers
            .into_iter()
            .map(|worker_metadata| Self::create_proto_metadata(worker_metadata, None))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(result)
    }

    async fn get_workers_metadata_internal(
        &self,
        request: GetWorkersMetadataRequest,
    ) -> Result<(Option<Cursor>, Vec<golem::worker::AgentMetadata>), WorkerExecutorError> {
        let component_id: ComponentId = request
            .component_id
            .and_then(|t| t.try_into().ok())
            .ok_or(WorkerExecutorError::invalid_request("Invalid component id"))?;

        let environment_id: EnvironmentId = request
            .environment_id
            .and_then(|t| t.try_into().ok())
            .ok_or(WorkerExecutorError::invalid_request("Invalid project id"))?;

        let filter: Option<AgentFilter> = match request.filter {
            Some(f) => Some(f.try_into().map_err(WorkerExecutorError::invalid_request)?),
            _ => None,
        };

        let (new_cursor, workers) = self
            .worker_enumeration_service()
            .get(
                &environment_id,
                &component_id,
                filter,
                request.cursor.map(ScanCursor::from).unwrap_or_default(),
                request.count,
                request.precise,
            )
            .instrument(info_span!("enumerate_workers"))
            .await?;

        let mut result = Vec::new();

        for worker_metadata in workers {
            let last_error_and_retry_count = Ctx::get_last_error_and_retry_count(
                self,
                &worker_metadata.owned_agent_id(),
                worker_metadata.agent_mode,
                &worker_metadata.last_known_status,
            )
            .await;
            let metadata =
                Self::create_proto_metadata(worker_metadata, last_error_and_retry_count)?;
            result.push(metadata);
        }

        Ok((new_cursor.map(Cursor::from), result))
    }

    async fn update_worker_internal(
        &self,
        request: UpdateWorkerRequest,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        let principal = extract_principal(&request.principal);

        let target_revision = request.target_revision.try_into().map_err(|e| {
            WorkerExecutorError::invalid_request(format!(
                "failed converting component_revision: {e}"
            ))
        })?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let mode = match request.mode() {
            UpdateMode::Automatic => WorkerUpdateMode::Automatic,
            UpdateMode::Manual => WorkerUpdateMode::Manual,
        };

        Worker::<Ctx>::update(
            self,
            &owned_agent_id,
            mode,
            target_revision,
            request.disable_wakeup,
            principal,
        )
        .await
    }

    async fn connect_worker_internal(
        &self,
        request: ConnectWorkerRequest,
    ) -> Result<Response<<Self as WorkerExecutor>::ConnectWorkerStream>, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        let metadata = Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id)
            .await?
            .ok_or(WorkerExecutorError::worker_not_found(
                owned_agent_id.agent_id(),
            ))?;

        self.ensure_not_failed(
            &owned_agent_id,
            metadata.agent_mode,
            &metadata.last_known_status,
        )
        .await?;

        if metadata.last_known_status.status != AgentStatus::Interrupted {
            let event_service = Worker::get_or_create_suspended(
                self,
                &owned_agent_id,
                None,
                Vec::new(),
                None,
                None,
                &InvocationContextStack::fresh(),
                principal,
            )
            .await?
            .event_service();

            let receiver = event_service.receiver();

            info!("Client connected");

            Ok(Response::new(WorkerEventStream::new(receiver)))
        } else {
            // We don't want 'connect' to resume interrupted workers
            Err(WorkerExecutorError::Interrupted {
                kind: InterruptKind::Interrupt(Timestamp::now_utc()),
            })
        }
    }

    async fn get_oplog_internal(
        &self,
        request: GetOplogRequest,
    ) -> Result<GetOplogResponse, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let agent_type_name =
            ParsedAgentId::parse_agent_type_name(&owned_agent_id.agent_id.agent_id).ok();

        let component_service = self.component_service();
        let identity = self
            .worker_service()
            .resolve_agent_identity(&owned_agent_id)
            .await?
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request(format!(
                    "agent {owned_agent_id} does not exist"
                ))
            })?;
        let agent_mode = identity.agent_mode;
        let chunk = match request.cursor {
            Some(cursor) => {
                let current_component_revision =
                    cursor.current_component_revision.try_into().map_err(|e| {
                        WorkerExecutorError::invalid_request(format!(
                            "failed converting component_revision: {e}"
                        ))
                    })?;

                get_public_oplog_page(
                    component_service.clone(),
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    agent_type_name.as_ref(),
                    current_component_revision,
                    OplogIndex::from_u64(cursor.next_oplog_index),
                    self.oplog_query_limits(request.count),
                )
                .await
                .map_err(WorkerExecutorError::unknown)?
            }
            None => {
                let start = OplogIndex::from_u64(request.from_oplog_index);
                let initial_component_revision = find_component_revision_at(
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    start,
                )
                .await?;

                get_public_oplog_page(
                    component_service.clone(),
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    agent_type_name.as_ref(),
                    initial_component_revision,
                    start,
                    self.oplog_query_limits(request.count),
                )
                .await
                .map_err(WorkerExecutorError::unknown)?
            }
        };

        let next = if chunk.entries.is_empty() {
            None
        } else {
            Some(golem::worker::OplogCursor {
                next_oplog_index: chunk.next_oplog_index.into(),
                current_component_revision: chunk.current_component_revision.into(),
            })
        };

        Ok(GetOplogResponse {
            result: Some(
                golem::workerexecutor::v1::get_oplog_response::Result::Success(
                    golem::workerexecutor::v1::GetOplogSuccessResponse {
                        entries: chunk.entries,
                        next,
                        first_index_in_chunk: chunk.first_index_in_chunk.into(),
                        last_index: chunk.last_index.into(),
                    },
                ),
            ),
        })
    }

    async fn get_oplog_entry_internal(
        &self,
        request: GetOplogEntryRequest,
    ) -> Result<(Vec<u8>, OwnedSemaphorePermit), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let identity = self
            .worker_service()
            .resolve_agent_identity(&owned_agent_id)
            .await?
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request(format!(
                    "agent {owned_agent_id} does not exist"
                ))
            })?;
        let agent_type_name =
            ParsedAgentId::parse_agent_type_name(&owned_agent_id.agent_id.agent_id).ok();

        let component_revision = request
            .component_revision
            .map(golem_common::model::component::ComponentRevision::try_from)
            .transpose()
            .map_err(|e| {
                WorkerExecutorError::invalid_request(format!("invalid component_revision: {e}"))
            })?;

        let admission = self
            .oplog_entry_reads
            .clone()
            .acquire_owned()
            .await
            .expect("the oplog entry read semaphore is never closed");
        let entry = get_public_oplog_entry(
            self.component_service(),
            self.oplog_service(),
            &owned_agent_id,
            identity.agent_mode,
            agent_type_name.as_ref(),
            OplogIndex::from_u64(request.oplog_index),
            component_revision,
        )
        .await?;
        let entry: golem::worker::OplogEntryWithIndex =
            entry.try_into().map_err(WorkerExecutorError::unknown)?;
        Ok((prost::Message::encode_to_vec(&entry), admission))
    }

    async fn search_oplog_internal(
        &self,
        request: SearchOplogRequest,
    ) -> Result<SearchOplogResponse, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let agent_type_name =
            ParsedAgentId::parse_agent_type_name(&owned_agent_id.agent_id.agent_id).ok();

        let component_service = self.component_service();
        let identity = self
            .worker_service()
            .resolve_agent_identity(&owned_agent_id)
            .await?
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request(format!(
                    "agent {owned_agent_id} does not exist"
                ))
            })?;
        if request.count == 0 {
            return Err(WorkerExecutorError::invalid_request(
                "oplog search count must be greater than zero",
            ));
        }
        if request
            .from_timestamp_millis
            .zip(request.to_timestamp_millis)
            .is_some_and(|(from, to)| from > to)
        {
            return Err(WorkerExecutorError::invalid_request(
                "oplog search 'from' must not be later than 'to'",
            ));
        }
        let query = PublicOplogSearchQuery {
            text: request.text.as_deref(),
            from: request.from_timestamp_millis.map(Timestamp::from),
            to: request.to_timestamp_millis.map(Timestamp::from),
        };
        let agent_mode = identity.agent_mode;

        let chunk = match request.cursor {
            Some(cursor) => {
                let current_component_revision =
                    cursor.current_component_revision.try_into().map_err(|e| {
                        WorkerExecutorError::invalid_request(format!(
                            "failed converting component_revision: {e}"
                        ))
                    })?;

                search_public_oplog_page(
                    component_service.clone(),
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    agent_type_name.as_ref(),
                    current_component_revision,
                    OplogIndex::from_u64(cursor.next_oplog_index),
                    self.oplog_query_limits(request.count),
                    self.services.config().limits.max_oplog_search_scan_size,
                    query,
                )
                .await
                .map_err(WorkerExecutorError::unknown)?
            }
            None => {
                let start = OplogIndex::INITIAL;
                let initial_component_revision = find_component_revision_at(
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    start,
                )
                .await?;
                search_public_oplog_page(
                    component_service.clone(),
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    agent_type_name.as_ref(),
                    initial_component_revision,
                    start,
                    self.oplog_query_limits(request.count),
                    self.services.config().limits.max_oplog_search_scan_size,
                    query,
                )
                .await
                .map_err(WorkerExecutorError::unknown)?
            }
        };

        let next = if chunk.next_oplog_index <= chunk.last_index {
            Some(golem::worker::OplogCursor {
                next_oplog_index: chunk.next_oplog_index.into(),
                current_component_revision: chunk.current_component_revision.into(),
            })
        } else {
            None
        };

        Ok(SearchOplogResponse {
            result: Some(
                golem::workerexecutor::v1::search_oplog_response::Result::Success(
                    golem::workerexecutor::v1::SearchOplogSuccessResponse {
                        entries: chunk.entries,
                        next,
                        scanned_through_index: chunk.scanned_through_index.map(Into::into),
                        scan_limit_reached: chunk.scan_limit_reached,
                        last_index: chunk.last_index.into(),
                    },
                ),
            ),
        })
    }

    async fn get_file_system_node_internal(
        &self,
        request: GetFileSystemNodeRequest,
    ) -> Result<GetFileSystemNodeResponse, WorkerExecutorError> {
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let path = CanonicalFilePath::from_abs_str(&request.path)
            .map_err(|e| WorkerExecutorError::invalid_request(format!("Invalid path: {e}")))?;

        let worker = self.get_or_create(&request).await?;

        let result = worker.get_file_system_node(path).await?;

        let response = match result {
            GetFileSystemNodeResult::Ok(entries) => GetFileSystemNodeResponse {
                result: Some(
                    golem::workerexecutor::v1::get_file_system_node_response::Result::DirSuccess(
                        golem::workerexecutor::v1::ListDirectorySuccessResponse {
                            nodes: entries.into_iter().map(|entry| entry.into()).collect(),
                        },
                    ),
                ),
            },
            GetFileSystemNodeResult::NotFound => GetFileSystemNodeResponse {
                result: Some(
                    golem::workerexecutor::v1::get_file_system_node_response::Result::NotFound(
                        golem_schema::proto::golem::common::Empty {},
                    ),
                ),
            },
            GetFileSystemNodeResult::File(file_node) => GetFileSystemNodeResponse {
                result: Some(
                    golem::workerexecutor::v1::get_file_system_node_response::Result::FileSuccess(
                        golem::workerexecutor::v1::ListFileDataSuccessResponse {
                            file: Some(file_node.into()),
                        },
                    ),
                ),
            },
        };

        Ok(response)
    }

    async fn get_agent_wallet_internal(
        &self,
        request: GetAgentWalletRequest,
    ) -> Result<GetAgentWalletResponse, WorkerExecutorError> {
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let worker = self.get_or_create(&request).await?;

        let wallet_cards = worker.get_wallet_cards().await?;
        let wallet_cards = wallet_cards
            .into_iter()
            .map(|card| golem_common::serialization::serialize(&card))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| {
                WorkerExecutorError::unknown(format!("Failed to encode wallet card: {e}"))
            })?;

        Ok(GetAgentWalletResponse {
            result: Some(
                golem::workerexecutor::v1::get_agent_wallet_response::Result::Success(
                    GetAgentWalletSuccess { wallet_cards },
                ),
            ),
        })
    }

    async fn get_file_contents_internal(
        &self,
        request: GetFileContentsRequest,
    ) -> Result<Result<FileReadResponse, FileReadError>, WorkerExecutorError> {
        Self::validate_auth_ctx(&request.auth_ctx)?;
        let path = validate_file_read_path(&request.file_path).and_then(|()| {
            CanonicalFilePath::from_abs_str(&request.file_path)
                .map_err(|_| FileReadError::InvalidTarget)
        });
        let selection = request
            .selection
            .ok_or(FileReadError::InvalidSelection)
            .and_then(FileByteSelection::try_from);
        let (path, selection) = match (path, selection) {
            (Ok(path), Ok(selection)) => (path, selection),
            (Err(error), _) | (_, Err(error)) => {
                return Ok(Err(error));
            }
        };
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        let owned_agent_id = self.canonicalize_owned_agent_id(&owned_agent_id).await?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        let worker = self.get_or_create(&request).await?;
        Ok(worker.read_file(path, selection).await)
    }

    async fn activate_plugin_internal(
        &self,
        request: ActivatePluginRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        let plugin_priority: PluginPriority = PluginPriority(request.plugin_priority);

        Worker::<Ctx>::activate_plugin(self, &owned_agent_id, plugin_priority, principal).await
    }

    async fn deactivate_plugin_internal(
        &self,
        request: DeactivatePluginRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let principal = extract_principal(&request.principal);

        let plugin_priority = PluginPriority(request.plugin_priority);

        Worker::<Ctx>::deactivate_plugin(self, &owned_agent_id, plugin_priority, principal).await
    }

    async fn process_oplog_entries_internal(
        &self,
        request: ProcessOplogEntriesRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or(WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(|error| {
                WorkerExecutorError::invalid_request(format!("failed converting auth_ctx: {error}"))
            })?;
        auth_ctx
            .authorize_system_only("process oplog entries")
            .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;

        let component_revision: golem_common::model::component::ComponentRevision =
            request.component_revision.try_into().map_err(|e| {
                WorkerExecutorError::invalid_request(format!("invalid component_revision: {e}"))
            })?;

        let idempotency_key: IdempotencyKey = request
            .idempotency_key
            .ok_or(WorkerExecutorError::invalid_request(
                "idempotency_key not found",
            ))?
            .into();

        let account_id: AccountId = request
            .account_id
            .ok_or(WorkerExecutorError::invalid_request("account_id not found"))?
            .try_into()
            .map_err(|e| {
                WorkerExecutorError::invalid_request(format!("invalid account_id: {e}"))
            })?;

        let config: Vec<(String, String)> = request.config.into_iter().collect();

        let metadata_dto: AgentMetadataDto = request
            .metadata
            .ok_or(WorkerExecutorError::invalid_request("metadata not found"))?
            .try_into()
            .map_err(|e: String| {
                WorkerExecutorError::invalid_request(format!("invalid metadata: {e}"))
            })?;

        let metadata = AgentMetadataForGuests {
            agent_id: metadata_dto.agent_id,
            args: vec![],
            env: metadata_dto.env.into_iter().collect(),
            config: TypedAgentConfigEntry::to_flat_map(&metadata_dto.config),
            status: metadata_dto.status,
            component_revision: metadata_dto.component_revision,
            retry_count: metadata_dto.retry_count as u64,
            environment_id: metadata_dto.environment_id,
        };

        let entries: Vec<golem_common::model::oplog::OplogEntry> = request
            .entries
            .into_iter()
            .map(golem_common::model::oplog::OplogEntry::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(WorkerExecutorError::invalid_request)?;

        let first_entry_index = OplogIndex::from_u64(request.first_entry_index);

        let worker = Worker::get_or_create_running(
            self,
            &owned_agent_id,
            None,
            Vec::new(),
            Some(component_revision),
            None,
            &InvocationContextStack::fresh(),
            Principal::anonymous(),
        )
        .await?;

        let _result = worker
            .invoke(AgentInvocation::ProcessOplogEntries {
                idempotency_key,
                account_id,
                config,
                metadata,
                first_entry_index,
                entries,
            })
            .await?;

        Ok(())
    }

    async fn deliver_card_transfer_internal(
        &self,
        request: DeliverCardTransferRequest,
    ) -> Result<(), WorkerExecutorError> {
        let owned_agent_id = extract_owned_agent_id(
            &request,
            |request| &request.target_agent_id,
            |request| &request.environment_id,
        )?;

        let auth_ctx: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or(WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(|error| {
                WorkerExecutorError::invalid_request(format!("failed converting auth_ctx: {error}"))
            })?;
        auth_ctx
            .authorize_system_only("deliver permission card transfer")
            .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;

        let transfer_id: uuid::Uuid = request
            .transfer_id
            .ok_or(WorkerExecutorError::invalid_request(
                "transfer_id not found",
            ))?
            .into();
        let source_card_id = CardId(
            request
                .source_card_id
                .ok_or(WorkerExecutorError::invalid_request(
                    "source_card_id not found",
                ))?
                .into(),
        );
        let card: StoredCard = std::panic::catch_unwind(|| desert_rust::deserialize(&request.card))
            .map_err(|_| WorkerExecutorError::invalid_request("invalid card: malformed payload"))?
            .map_err(|error| {
                WorkerExecutorError::invalid_request(format!("invalid card: {error}"))
            })?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        if Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id)
            .await?
            .is_none()
        {
            let component = self
                .component_service()
                .get_metadata(owned_agent_id.agent_id.component_id, None)
                .await?;
            let parsed_agent_id =
                ParsedAgentId::parse(&owned_agent_id.agent_id.agent_id, &component.metadata)
                    .map_err(|error| {
                        WorkerExecutorError::invalid_request(format!("Invalid agent id: {error}"))
                    })?;
            let target_context =
                agent_monomorphization_context(&component, &owned_agent_id, &parsed_agent_id);
            if !card_matches_agent_recipient(&card, &target_context) {
                return Err(WorkerExecutorError::invalid_request(
                    PERMISSION_CARD_INSTALL_RECIPIENT_MISMATCH,
                ));
            }
        }

        let (worker, _response_lease) =
            if golem_common::model::agent::OwnerKind::is_reserved_instance_name(
                &owned_agent_id.agent_id.agent_id,
            ) {
                Worker::get_exact_existing_suspended_for_response(
                    self,
                    &owned_agent_id,
                    request.principal(),
                )
                .await?
            } else {
                self.get_or_create_pending_with_freshness(
                    &request,
                    InvocationFreshnessDisposition::MayExist,
                )
                .await?
            };
        worker
            .receive_card_transfer(transfer_id, source_card_id, card)
            .await
    }

    fn create_proto_metadata(
        metadata: AgentMetadata,
        last_error_and_retry_count: Option<LastError>,
    ) -> Result<golem::worker::AgentMetadata, WorkerExecutorError> {
        let update_metadata = |pending: Option<&golem_common::model::PendingUpdateRef>| {
            use golem_common::model::PendingUpdateKind;

            let Some(pending) = pending else {
                return (None, UpdateMode::Manual as i32, None);
            };
            let (mode, assisted) = match &pending.kind {
                PendingUpdateKind::Automatic => (UpdateMode::Automatic, None),
                PendingUpdateKind::SnapshotBased { .. } => (UpdateMode::Manual, None),
                PendingUpdateKind::SnapshotAssistedAutomatic(selection) => (
                    UpdateMode::Automatic,
                    Some(golem::worker::SnapshotAssistedUpdateMetadata {
                        source_component_revision: selection.snapshot.component_revision.into(),
                        source_revision_start_index: selection.source_revision_start_index.into(),
                        snapshot_index: selection.snapshot.index.into(),
                        snapshot_revision: selection.snapshot.component_revision.into(),
                        filesystem_snapshot: selection
                            .snapshot
                            .filesystem_snapshot
                            .clone()
                            .map(String::from),
                    }),
                ),
            };
            (Some(pending.admission_index.into()), mode as i32, assisted)
        };

        let mut updates = Vec::new();

        let latest_status = metadata.last_known_status;
        for pending_invocation in &latest_status.pending_invocations {
            if let Some(target_revision) = pending_invocation.manual_update_target_revision {
                updates.push(golem::worker::UpdateRecord {
                    timestamp: Some(pending_invocation.timestamp.into()),
                    target_revision: target_revision.into(),
                    update: Some(golem::worker::update_record::Update::Pending(
                        golem::worker::PendingUpdate {},
                    )),
                    pending_update_index: Some(pending_invocation.oplog_index.into()),
                    mode: UpdateMode::Manual as i32,
                    snapshot_assisted_details: None,
                });
            }
        }
        for pending_update in &latest_status.pending_updates {
            let (pending_update_index, mode, snapshot_assisted_details) =
                update_metadata(Some(pending_update));
            updates.push(golem::worker::UpdateRecord {
                timestamp: Some(pending_update.timestamp.into()),
                target_revision: pending_update.target_revision.into(),
                update: Some(golem::worker::update_record::Update::Pending(
                    golem::worker::PendingUpdate {},
                )),
                pending_update_index,
                mode,
                snapshot_assisted_details,
            });
        }
        for successful_update in &latest_status.successful_updates {
            let (pending_update_index, mode, snapshot_assisted_details) =
                update_metadata(successful_update.pending_update.as_ref());
            updates.push(golem::worker::UpdateRecord {
                timestamp: Some(successful_update.timestamp.into()),
                target_revision: successful_update.target_revision.into(),
                update: Some(golem::worker::update_record::Update::Successful(
                    golem::worker::SuccessfulUpdate {},
                )),
                pending_update_index,
                mode,
                snapshot_assisted_details,
            });
        }
        for failed_update in &latest_status.failed_updates {
            let (pending_update_index, mode, snapshot_assisted_details) =
                update_metadata(failed_update.pending_update.as_ref());
            updates.push(golem::worker::UpdateRecord {
                timestamp: Some(failed_update.timestamp.into()),
                target_revision: failed_update.target_revision.into(),
                update: Some(golem::worker::update_record::Update::Failed(
                    golem::worker::FailedUpdate {
                        details: failed_update.details.clone(),
                    },
                )),
                pending_update_index,
                mode,
                snapshot_assisted_details,
            });
        }
        updates.sort_by_key(|record| {
            record.timestamp.as_ref().unwrap().seconds * 1_000_000_000
                + record.timestamp.as_ref().unwrap().nanos as i64
        });

        let mut owned_resources = Vec::new();
        for (resource_id, resource) in latest_status.owned_resources {
            owned_resources.push(to_protobuf_resource_description(resource_id, resource));
        }

        let active_plugins = latest_status.active_plugins;

        Ok(golem::worker::AgentMetadata {
            agent_id: Some(metadata.agent_id.into()),
            owner_kind: metadata.owner_kind.into(),
            environment_id: Some(metadata.environment_id.into()),
            env: HashMap::from_iter(metadata.env.iter().cloned()),
            config: metadata
                .config
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, String>>()
                .map_err(|error| {
                    WorkerExecutorError::unknown(format!(
                        "failed converting agent configuration: {error}"
                    ))
                })?,
            created_by: Some(metadata.created_by.into()),
            component_revision: latest_status.component_revision.into(),
            status: Into::<golem::worker::AgentStatus>::into(latest_status.status).into(),
            retry_count: last_error_and_retry_count
                .as_ref()
                .and_then(|last_error| {
                    latest_status
                        .current_retry_state
                        .get(&last_error.retry_from)
                        .map(|s| s.retry_count())
                })
                .unwrap_or_default(),
            pending_invocation_count: latest_status.pending_invocations.len() as u64,
            updates,
            created_at: Some(metadata.created_at.into()),
            last_error: last_error_and_retry_count
                .map(|last_error| last_error.error.to_string(&last_error.stderr)),
            last_error_kind: latest_status.last_error_kind.map(|kind| match kind {
                OplogErrorKind::Invocation => golem::worker::OplogErrorKind::Invocation as i32,
                OplogErrorKind::Recovery => golem::worker::OplogErrorKind::Recovery as i32,
            }),
            component_size: latest_status.component_size,
            total_linear_memory_size: latest_status.total_linear_memory_size,
            owned_resources,
            active_plugins: active_plugins.into_iter().map(|id| id.into()).collect(),
            skipped_regions: latest_status
                .skipped_regions
                .into_regions()
                .map(|region| region.into())
                .collect(),
            deleted_regions: latest_status
                .deleted_regions
                .into_regions()
                .map(|region| region.into())
                .collect(),
            oplog_idx: u64::from(latest_status.oplog_idx),
            fingerprint: Some(metadata.fingerprint.0.into()),
        })
    }
}

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static> UsesAllDeps
    for WorkerExecutorImpl<Ctx, Svcs>
{
    type Ctx = Ctx;

    fn all(&self) -> &All<Ctx> {
        self.services.all()
    }
}

#[tonic::async_trait]
impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static>
    WorkerExecutor for WorkerExecutorImpl<Ctx, Svcs>
{
    async fn create_worker(
        &self,
        request: Request<golem::workerexecutor::v1::CreateWorkerRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::CreateWorkerResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "create_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        match self
            .create_worker_internal(request, true)
            .instrument(record.span.clone())
            .await
        {
            Ok(fingerprint) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::CreateWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::create_worker_response::Result::Success(
                            golem::workerexecutor::v1::CreateWorkerSuccessResponse {
                                instance_id: Some(fingerprint.0.into()),
                            },
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::CreateWorkerResponse {
                        result: Some(
                            golem::workerexecutor::v1::create_worker_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn prepare_worker(
        &self,
        request: Request<golem::workerexecutor::v1::CreateWorkerRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::CreateWorkerResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "prepare_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        match self
            .create_worker_internal(request, false)
            .instrument(record.span.clone())
            .await
        {
            Ok(fingerprint) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::CreateWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::create_worker_response::Result::Success(
                            golem::workerexecutor::v1::CreateWorkerSuccessResponse {
                                instance_id: Some(fingerprint.0.into()),
                            },
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::CreateWorkerResponse {
                        result: Some(
                            golem::workerexecutor::v1::create_worker_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    type ConnectWorkerStream = ResponseStream;

    async fn connect_worker(
        &self,
        request: Request<golem::workerexecutor::v1::ConnectWorkerRequest>,
    ) -> ResponseResult<Self::ConnectWorkerStream> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "connect_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        match self
            .connect_worker_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(stream) => Ok(record.succeed(stream)),
            Err(mut err) => Err(record.fail(err.clone().into(), &mut err)),
        }
    }

    async fn delete_worker(
        &self,
        request: Request<golem::workerexecutor::v1::DeleteWorkerRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::DeleteWorkerResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "delete_worker",
            agent_id = proto_agent_id_string(&request.agent_id)
        );

        match self
            .delete_worker_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(_) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::DeleteWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::delete_worker_response::Result::Success(
                            golem_schema::proto::golem::common::Empty {},
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::DeleteWorkerResponse {
                        result: Some(
                            golem::workerexecutor::v1::delete_worker_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn complete_promise(
        &self,
        request: Request<golem::workerexecutor::v1::CompletePromiseRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::CompletePromiseResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "complete_promise",
            promise_id = proto_promise_id_string(&request.promise_id)
        );

        match self
            .complete_promise_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(success) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::CompletePromiseResponse {
                    result: Some(
                        golem::workerexecutor::v1::complete_promise_response::Result::Success(
                            success,
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::CompletePromiseResponse {
                        result: Some(
                            golem::workerexecutor::v1::complete_promise_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn interrupt_worker(
        &self,
        request: Request<golem::workerexecutor::v1::InterruptWorkerRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::InterruptWorkerResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "interrupt_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        match self
            .interrupt_worker_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(_) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::InterruptWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::interrupt_worker_response::Result::Success(
                            golem_schema::proto::golem::common::Empty {},
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::InterruptWorkerResponse {
                        result: Some(
                            golem::workerexecutor::v1::interrupt_worker_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn revoke_shards(
        &self,
        request: Request<golem::workerexecutor::v1::RevokeShardsRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::RevokeShardsResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!("revoke_shards",);

        match self
            .revoke_shards_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(_) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::RevokeShardsResponse {
                    result: Some(
                        golem::workerexecutor::v1::revoke_shards_response::Result::Success(
                            golem_schema::proto::golem::common::Empty {},
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::RevokeShardsResponse {
                        result: Some(
                            golem::workerexecutor::v1::revoke_shards_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn assign_shards(
        &self,
        request: Request<golem::workerexecutor::v1::AssignShardsRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::AssignShardsResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!("assign_shards",);

        match self
            .assign_shards_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(_) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::AssignShardsResponse {
                    result: Some(
                        golem::workerexecutor::v1::assign_shards_response::Result::Success(
                            golem_schema::proto::golem::common::Empty {},
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::AssignShardsResponse {
                        result: Some(
                            golem::workerexecutor::v1::assign_shards_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn get_agent_metadata(
        &self,
        request: Request<golem::workerexecutor::v1::GetAgentMetadataRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::GetAgentMetadataResponse>, Status> {
        let request = request.into_inner();

        let record = recorded_grpc_api_request!(
            "get_agent_metadata",
            agent_id = proto_agent_id_string(&request.agent_id)
        );

        let result = self
            .get_agent_metadata_internal(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(result) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::GetAgentMetadataResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_agent_metadata_response::Result::Success(
                            result,
                        ),
                    ),
                },
            ))),
            Err(err @ WorkerExecutorError::AgentNotFound { .. }) => record.succeed(Ok(
                Response::new(golem::workerexecutor::v1::GetAgentMetadataResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_agent_metadata_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                }),
            )),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::GetAgentMetadataResponse {
                        result: Some(
                            golem::workerexecutor::v1::get_agent_metadata_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn resume_worker(
        &self,
        request: Request<golem::workerexecutor::v1::ResumeWorkerRequest>,
    ) -> Result<Response<golem::workerexecutor::v1::ResumeWorkerResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "resume_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        match self
            .resume_worker_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(_) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::ResumeWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::resume_worker_response::Result::Success(
                            golem_schema::proto::golem::common::Empty {},
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    golem::workerexecutor::v1::ResumeWorkerResponse {
                        result: Some(
                            golem::workerexecutor::v1::resume_worker_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn get_running_workers_metadata(
        &self,
        request: Request<GetRunningWorkersMetadataRequest>,
    ) -> Result<Response<GetRunningWorkersMetadataResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_running_workers_metadata",
            component_id = ComponentId::render_proto(request.component_id),
        );

        let result = self
            .get_running_workers_metadata_internal(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(workers) => record.succeed(Ok(Response::new(
                golem::workerexecutor::v1::GetRunningWorkersMetadataResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_running_workers_metadata_response::Result::Success(
                            golem::workerexecutor::v1::GetRunningWorkersMetadataSuccessResponse {
                                workers
                            }
                        ),
                    ),
                },
            ))),
            Err(mut err) => record.fail(
                Ok(Response::new(
                    GetRunningWorkersMetadataResponse {
                        result: Some(
                            golem::workerexecutor::v1::get_running_workers_metadata_response::Result::Failure(
                                err.clone().into(),
                            ),
                        ),
                    },
                )),
                &mut err,
            ),
        }
    }

    async fn get_workers_metadata(
        &self,
        request: Request<GetWorkersMetadataRequest>,
    ) -> Result<Response<GetWorkersMetadataResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_workers_metadata",
            component_id = ComponentId::render_proto(request.component_id),
        );

        let result = self
            .get_workers_metadata_internal(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok((cursor, workers)) => {
                record.succeed(Ok(Response::new(GetWorkersMetadataResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_workers_metadata_response::Result::Success(
                            golem::workerexecutor::v1::GetWorkersMetadataSuccessResponse {
                                workers,
                                cursor,
                            },
                        ),
                    ),
                })))
            }
            Err(mut err) => record.fail(
                Ok(Response::new(GetWorkersMetadataResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_workers_metadata_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn update_worker(
        &self,
        request: Request<UpdateWorkerRequest>,
    ) -> Result<Response<UpdateWorkerResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "update_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
            target_revision = request.target_revision,
        );

        match self
            .update_worker_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(update_attempt_index) => record.succeed(Ok(Response::new(UpdateWorkerResponse {
                result: Some(
                    golem::workerexecutor::v1::update_worker_response::Result::Success(
                        update_attempt_index.into(),
                    ),
                ),
            }))),
            Err(mut err) => record.fail(
                Ok(Response::new(UpdateWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::update_worker_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn get_oplog(
        &self,
        request: Request<GetOplogRequest>,
    ) -> Result<Response<GetOplogResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_oplog",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let result = self
            .get_oplog_internal(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(response) => record.succeed(Ok(Response::new(response))),
            Err(mut err) => record.fail(
                Ok(Response::new(GetOplogResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_oplog_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    type GetOplogEntryStream =
        Pin<Box<dyn Stream<Item = Result<GetOplogEntryResponse, Status>> + Send + 'static>>;

    async fn get_oplog_entry(
        &self,
        request: Request<GetOplogEntryRequest>,
    ) -> ResponseResult<Self::GetOplogEntryStream> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_oplog_entry",
            agent_id = proto_agent_id_string(&request.agent_id),
            oplog_index = request.oplog_index,
        );

        let result = self
            .get_oplog_entry_internal(request)
            .instrument(record.span.clone())
            .await;

        use golem::workerexecutor::v1::get_oplog_entry_response::Result as Frame;
        let stream: Self::GetOplogEntryStream = match result {
            Ok((encoded, admission)) => record.succeed(Box::pin(oplog_entry_frames(
                encoded,
                OPLOG_ENTRY_CHUNK_SIZE,
                admission,
            ))),
            Err(mut err) => {
                let stream: Self::GetOplogEntryStream =
                    Box::pin(futures::stream::iter([Ok(GetOplogEntryResponse {
                        result: Some(Frame::Failure(err.clone().into())),
                    })]));
                record.fail(stream, &mut err)
            }
        };
        Ok(Response::new(stream))
    }

    async fn search_oplog(
        &self,
        request: Request<SearchOplogRequest>,
    ) -> Result<Response<SearchOplogResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "search_oplog",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let result = self
            .search_oplog_internal(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(response) => record.succeed(Ok(Response::new(response))),
            Err(mut err) => record.fail(
                Ok(Response::new(SearchOplogResponse {
                    result: Some(
                        golem::workerexecutor::v1::search_oplog_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn fork_worker(
        &self,
        request: Request<ForkWorkerRequest>,
    ) -> Result<Response<ForkWorkerResponse>, Status> {
        let request = request.into_inner();

        let record = recorded_grpc_api_request!(
            "fork_worker",
            source_agent_id = proto_agent_id_string(&request.source_agent_id),
            target_agent_id = proto_agent_id_string(&request.target_agent_id),
        );

        let result = self
            .fork_worker_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(_) => record.succeed(Ok(Response::new(ForkWorkerResponse {
                result: Some(
                    golem::workerexecutor::v1::fork_worker_response::Result::Success(
                        golem_schema::proto::golem::common::Empty {},
                    ),
                ),
            }))),
            Err(mut err) => record.fail(
                Ok(Response::new(ForkWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::fork_worker_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn revert_worker(
        &self,
        request: Request<RevertWorkerRequest>,
    ) -> Result<Response<RevertWorkerResponse>, Status> {
        let request = request.into_inner();

        let record = recorded_grpc_api_request!(
            "revert_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let result = self
            .revert_worker_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(_) => record.succeed(Ok(Response::new(RevertWorkerResponse {
                result: Some(
                    golem::workerexecutor::v1::revert_worker_response::Result::Success(
                        golem_schema::proto::golem::common::Empty {},
                    ),
                ),
            }))),
            Err(mut err) => record.fail(
                Ok(Response::new(RevertWorkerResponse {
                    result: Some(
                        golem::workerexecutor::v1::revert_worker_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn resolve_revert_last_invocations(
        &self,
        request: Request<ResolveRevertLastInvocationsRequest>,
    ) -> Result<Response<ResolveRevertLastInvocationsResponse>, Status> {
        let request = request.into_inner();

        let record = recorded_grpc_api_request!(
            "resolve_revert_last_invocations",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let result = self
            .resolve_revert_last_invocations_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(resolved) => {
                record.succeed(Ok(Response::new(ResolveRevertLastInvocationsResponse {
                    result: Some(resolve_revert_last_invocations_response::Result::Success(
                        golem::common::ResolvedRevert {
                            last_oplog_index: resolved.last_oplog_index.as_u64(),
                            observed_oplog_index: resolved.observed_oplog_index.as_u64(),
                        },
                    )),
                })))
            }
            Err(mut err) => record.fail(
                Ok(Response::new(ResolveRevertLastInvocationsResponse {
                    result: Some(resolve_revert_last_invocations_response::Result::Failure(
                        err.clone().into(),
                    )),
                })),
                &mut err,
            ),
        }
    }

    async fn cancel_invocation(
        &self,
        request: Request<CancelInvocationRequest>,
    ) -> Result<Response<CancelInvocationResponse>, Status> {
        let request = request.into_inner();

        let record = recorded_grpc_api_request!(
            "cancel_invocation",
            agent_id = proto_agent_id_string(&request.agent_id),
            idempotency_key = proto_idempotency_key_string(&request.idempotency_key),
        );

        let result = self
            .cancel_invocation_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(canceled) => record.succeed(Ok(Response::new(CancelInvocationResponse {
                result: Some(
                    golem::workerexecutor::v1::cancel_invocation_response::Result::Success(
                        canceled,
                    ),
                ),
            }))),
            Err(mut err) => record.fail(
                Ok(Response::new(CancelInvocationResponse {
                    result: Some(
                        golem::workerexecutor::v1::cancel_invocation_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn get_file_system_node(
        &self,
        request: Request<GetFileSystemNodeRequest>,
    ) -> ResponseResult<GetFileSystemNodeResponse> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_file_system_node",
            agent_id = proto_agent_id_string(&request.agent_id),
            path = request.path,
        );

        let result = self
            .get_file_system_node_internal(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(response) => record.succeed(Ok(Response::new(response))),
            Err(mut err) => record.fail(
                Ok(Response::new(GetFileSystemNodeResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_file_system_node_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn get_agent_wallet(
        &self,
        request: Request<GetAgentWalletRequest>,
    ) -> ResponseResult<GetAgentWalletResponse> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_agent_wallet",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let result = self
            .get_agent_wallet_internal(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(response) => record.succeed(Ok(Response::new(response))),
            Err(mut err) => record.fail(
                Ok(Response::new(GetAgentWalletResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_agent_wallet_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    type GetFileContentsStream =
        Pin<Box<dyn Stream<Item = Result<GetFileContentsResponse, Status>> + Send + 'static>>;

    async fn get_file_contents(
        &self,
        request: Request<GetFileContentsRequest>,
    ) -> ResponseResult<Self::GetFileContentsStream> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_file_contents",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let result = self
            .get_file_contents_internal(request)
            .instrument(record.span.clone())
            .await;

        use golem::workerexecutor::v1::get_file_contents_response::Result as Frame;
        let stream: Self::GetFileContentsStream = match result {
            Ok(Ok(response)) => {
                let head = futures::stream::iter([Ok(GetFileContentsResponse {
                    result: Some(Frame::Header(response.head.into())),
                })]);
                let body = response.body.map(|item| {
                    Ok(GetFileContentsResponse {
                        result: Some(match item {
                            Ok(bytes) => Frame::Success(bytes.into()),
                            Err(error) => {
                                Frame::ReadFailure(golem::worker::FileReadError::from(error) as i32)
                            }
                        }),
                    })
                });
                record.succeed(Box::pin(head.chain(body)))
            }
            Ok(Err(mut error)) => {
                let stream: Self::GetFileContentsStream =
                    Box::pin(futures::stream::iter([Ok(GetFileContentsResponse {
                        result: Some(Frame::ReadFailure(
                            golem::worker::FileReadError::from(error) as i32,
                        )),
                    })]));
                record.fail(stream, &mut error)
            }
            Err(mut err) => {
                let res = GetFileContentsResponse {
                    result: Some(
                        golem::workerexecutor::v1::get_file_contents_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                };

                let err_stream: Self::GetFileContentsStream =
                    Box::pin(tokio_stream::iter(vec![Ok(res)]));

                record.fail(err_stream, &mut err)
            }
        };
        Ok(Response::new(stream))
    }

    async fn activate_plugin(
        &self,
        request: Request<ActivatePluginRequest>,
    ) -> Result<Response<ActivatePluginResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "activate_plugin",
            agent_id = proto_agent_id_string(&request.agent_id),
            plugin_priority = request.plugin_priority
        );

        let result = self
            .activate_plugin_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(_) => record.succeed(Ok(Response::new(ActivatePluginResponse {
                result: Some(
                    golem::workerexecutor::v1::activate_plugin_response::Result::Success(
                        golem_schema::proto::golem::common::Empty {},
                    ),
                ),
            }))),
            Err(mut err) => record.fail(
                Ok(Response::new(ActivatePluginResponse {
                    result: Some(
                        golem::workerexecutor::v1::activate_plugin_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    async fn deactivate_plugin(
        &self,
        request: Request<DeactivatePluginRequest>,
    ) -> Result<Response<DeactivatePluginResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "deactivate_plugin",
            agent_id = proto_agent_id_string(&request.agent_id),
            plugin_priority = request.plugin_priority
        );

        let result = self
            .deactivate_plugin_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(_) => record.succeed(Ok(Response::new(DeactivatePluginResponse {
                result: Some(
                    golem::workerexecutor::v1::deactivate_plugin_response::Result::Success(
                        golem_schema::proto::golem::common::Empty {},
                    ),
                ),
            }))),
            Err(mut err) => record.fail(
                Ok(Response::new(DeactivatePluginResponse {
                    result: Some(
                        golem::workerexecutor::v1::deactivate_plugin_response::Result::Failure(
                            err.clone().into(),
                        ),
                    ),
                })),
                &mut err,
            ),
        }
    }

    type InvokeAgentSessionStream = invocation_session::InvocationSessionStream;

    async fn invoke_agent_session(
        &self,
        request: Request<tonic::Streaming<InvocationRequest>>,
    ) -> ResponseResult<Self::InvokeAgentSessionStream> {
        invocation_session::invoke_agent_session(self, request).await
    }

    async fn control_durable_stream_attachment(
        &self,
        request: Request<DurableStreamAttachmentControlRequest>,
    ) -> ResponseResult<DurableStreamAttachmentControlResponse> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "control_durable_stream_attachment",
            agent_id = proto_agent_id_string(&request.producer_agent_id),
        );
        match self
            .control_durable_stream_attachment_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(result) => {
                record.succeed(Ok(Response::new(DurableStreamAttachmentControlResponse {
                    result: Some(result),
                })))
            }
            Err(DurableStreamRemoteError::Unavailable) => {
                let message = "durable stream producer is unavailable";
                record.fail(
                    Err(Status::unavailable(message)),
                    &mut WorkerExecutorError::runtime(message),
                )
            }
            Err(DurableStreamRemoteError::Other(mut error)) => record.fail(
                Ok(Response::new(DurableStreamAttachmentControlResponse {
                    result: Some(durable_stream_attachment_control_response::Result::Failure(
                        error.clone().into(),
                    )),
                })),
                &mut error,
            ),
        }
    }

    async fn read_durable_stream_segment(
        &self,
        request: Request<DurableStreamSegmentReadRequest>,
    ) -> ResponseResult<DurableStreamSegmentReadResponse> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "read_durable_stream_segment",
            agent_id = proto_agent_id_string(&request.producer_agent_id),
        );
        match self
            .read_durable_stream_segment_internal(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(payload) => record.succeed(Ok(Response::new(DurableStreamSegmentReadResponse {
                result: Some(durable_stream_segment_read_response::Result::Payload(
                    payload,
                )),
            }))),
            Err(DurableStreamRemoteError::Unavailable) => {
                let message = "durable stream producer is unavailable";
                record.fail(
                    Err(Status::unavailable(message)),
                    &mut WorkerExecutorError::runtime(message),
                )
            }
            Err(DurableStreamRemoteError::Other(mut error)) => record.fail(
                Ok(Response::new(DurableStreamSegmentReadResponse {
                    result: Some(durable_stream_segment_read_response::Result::Failure(
                        error.clone().into(),
                    )),
                })),
                &mut error,
            ),
        }
    }

    async fn create_stream_session(
        &self,
        request: Request<golem::workerexecutor::v1::CreateStreamSessionRequest>,
    ) -> ResponseResult<golem::workerexecutor::v1::CreateStreamSessionResponse> {
        use golem::workerexecutor::v1::create_stream_session_response::Result as Outcome;
        let result = self
            .create_stream_session_internal(request.into_inner())
            .await;
        Ok(Response::new(
            golem::workerexecutor::v1::CreateStreamSessionResponse {
                result: Some(match result {
                    Ok(success) => Outcome::Success(success),
                    Err(error) => Outcome::Failure(error.into()),
                }),
            },
        ))
    }

    type ReadStreamSlotStream =
        Pin<Box<dyn Stream<Item = Result<ReadStreamSlotResponse, Status>> + Send + 'static>>;

    async fn read_stream_slot(
        &self,
        request: Request<ReadStreamSlotRequest>,
    ) -> ResponseResult<Self::ReadStreamSlotStream> {
        use golem::workerexecutor::v1::read_stream_slot_response::Result as Outcome;
        let request = request.into_inner();
        let worker = match extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)
        {
            Ok(id) => self.stream_slot_worker(&id, request.auth_ctx.clone()).await,
            Err(error) => Err(error.into()),
        };
        let result = match worker {
            Ok((worker, _response_lease)) => match request.try_into() {
                Ok(request) => worker.read_stream_slot(request).await,
                Err(error) => Err(DurableStreamRemoteError::Other(error)),
            },
            Err(error) => Err(error),
        };
        let result = match result {
            Ok(Some(value)) => Outcome::Success(value.into()),
            Ok(None) => Outcome::NotFound(golem_schema::proto::golem::common::Empty {}),
            Err(DurableStreamRemoteError::Other(error)) => Outcome::Failure(error.into()),
            Err(DurableStreamRemoteError::Unavailable) => {
                return Err(Status::unavailable(
                    "durable stream producer is unavailable",
                ));
            }
        };
        Ok(Response::new(Box::pin(futures::stream::once(async move {
            Ok(ReadStreamSlotResponse {
                result: Some(result),
            })
        }))))
    }

    async fn append_to_stream_slot(
        &self,
        request: Request<AppendToStreamSlotRequest>,
    ) -> ResponseResult<AppendToStreamSlotResponse> {
        let request = request.into_inner();
        let result = async {
            let id = extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
            let auth_ctx = request.auth_ctx.clone();
            let (worker, _response_lease) = self.stream_slot_worker(&id, auth_ctx).await?;
            let outcome = worker.append_to_stream_slot(request.into()).await?;
            Ok::<_, DurableStreamRemoteError<WorkerExecutorError>>(
                AppendToStreamSlotResponse::from(outcome),
            )
        }
        .await;
        match result {
            Ok(response) => Ok(Response::new(response)),
            Err(DurableStreamRemoteError::Unavailable) => Err(Status::unavailable(
                "durable stream producer is unavailable",
            )),
            Err(DurableStreamRemoteError::Other(error)) => {
                Ok(Response::new(AppendToStreamSlotResponse {
                    result: Some(
                        golem::workerexecutor::v1::append_to_stream_slot_response::Result::Failure(
                            error.into(),
                        ),
                    ),
                    invocation_key: None,
                    expiry_policy: None,
                    expiry_deadline_millis: None,
                    stream_head_offset: Vec::new(),
                    stream_closed: None,
                }))
            }
        }
    }

    async fn fork_stream_slot(
        &self,
        request: Request<ForkStreamSlotRequest>,
    ) -> ResponseResult<ForkStreamSlotResponse> {
        let request = request.into_inner();
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| Status::permission_denied("fork stream slot is system-only"))?
            .try_into()
            .map_err(Status::permission_denied)?;
        if auth_ctx != AuthCtx::System {
            return Err(Status::permission_denied("fork stream slot is system-only"));
        }
        Ok(Response::new(
            self.services
                .worker_fork_service()
                .fork_stream_slot(request)
                .await,
        ))
    }

    async fn process_oplog_entries(
        &self,
        request: Request<ProcessOplogEntriesRequest>,
    ) -> ResponseResult<ProcessOplogEntriesResponse> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "process_oplog_entries",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let result = self
            .process_oplog_entries_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(_) => record.succeed(Ok(Response::new(ProcessOplogEntriesResponse {
                result: Some(process_oplog_entries_response::Result::Success(
                    golem_schema::proto::golem::common::Empty {},
                )),
            }))),
            Err(mut err) => record.fail(
                Ok(Response::new(ProcessOplogEntriesResponse {
                    result: Some(process_oplog_entries_response::Result::Failure(
                        err.clone().into(),
                    )),
                })),
                &mut err,
            ),
        }
    }

    async fn deliver_card_transfer(
        &self,
        request: Request<DeliverCardTransferRequest>,
    ) -> ResponseResult<DeliverCardTransferResponse> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "deliver_card_transfer",
            agent_id = proto_agent_id_string(&request.target_agent_id),
        );

        let result = self
            .deliver_card_transfer_internal(request)
            .instrument(record.span.clone())
            .await;

        match result {
            Ok(()) => record.succeed(Ok(Response::new(DeliverCardTransferResponse {
                result: Some(deliver_card_transfer_response::Result::Success(
                    golem_schema::proto::golem::common::Empty {},
                )),
            }))),
            Err(mut error) => record.fail(
                Ok(Response::new(DeliverCardTransferResponse {
                    result: Some(deliver_card_transfer_response::Result::Failure(
                        error.clone().into(),
                    )),
                })),
                &mut error,
            ),
        }
    }
}

pub struct WorkerEventStream {
    inner:
        Pin<Box<dyn Stream<Item = Result<InternalWorkerEvent, BroadcastStreamRecvError>> + Send>>,
}

impl WorkerEventStream {
    pub fn new(receiver: WorkerEventReceiver) -> Self {
        record_new_grpc_api_active_stream();
        WorkerEventStream {
            inner: Box::pin(receiver.to_stream()),
        }
    }
}

impl Drop for WorkerEventStream {
    fn drop(&mut self) {
        record_closed_grpc_api_active_stream();
    }
}

impl Stream for WorkerEventStream {
    type Item = Result<golem::worker::LogEvent, Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let WorkerEventStream { inner } = self.get_mut();
        match inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(event))) => {
                Poll::Ready(Some(Ok(AgentEvent::from(event).try_into().unwrap())))
            }
            Poll::Ready(Some(Err(BroadcastStreamRecvError::Lagged(n)))) => {
                Poll::Ready(Some(Ok(AgentEvent::ClientLagged {
                    number_of_missed_messages: n,
                }
                .try_into()
                .unwrap())))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn extract_principal(
    proto_principal: &Option<golem_api_grpc::proto::golem::component::Principal>,
) -> Principal {
    proto_principal
        .as_ref()
        .and_then(|p| {
            let result: Result<Principal, String> = p.clone().try_into();
            result.ok()
        })
        .unwrap_or_else(Principal::anonymous)
}

fn extract_owned_agent_id<T>(
    request: &T,
    get_agent_id: impl FnOnce(&T) -> &Option<golem::worker::AgentId>,
    get_environment_id: impl FnOnce(&T) -> &Option<golem::common::EnvironmentId>,
) -> Result<OwnedAgentId, WorkerExecutorError> {
    let agent_id = get_agent_id(request)
        .as_ref()
        .ok_or(WorkerExecutorError::invalid_request("agent_id not found"))?;

    AgentId::validate_length(&agent_id.name).map_err(WorkerExecutorError::invalid_request)?;

    let agent_id = agent_id
        .clone()
        .try_into()
        .map_err(WorkerExecutorError::invalid_request)?;

    let environment_id =
        get_environment_id(request)
            .as_ref()
            .ok_or(WorkerExecutorError::invalid_request(
                "environment_id not found",
            ))?;
    let environment_id: EnvironmentId = (*environment_id)
        .try_into()
        .map_err(WorkerExecutorError::invalid_request)?;

    Ok(OwnedAgentId::new(environment_id, &agent_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem::workerexecutor::v1::get_oplog_entry_response::Result as Frame;
    use test_r::test;

    async fn frame_chunks(encoded: Vec<u8>, chunk_size: usize) -> Vec<Vec<u8>> {
        oplog_entry_frames(encoded, chunk_size, ())
            .map(|frame| match frame.expect("frame").result {
                Some(Frame::Chunk(chunk)) => chunk,
                other => panic!("expected a chunk frame, got {other:?}"),
            })
            .collect()
            .await
    }

    #[test]
    async fn oplog_entry_frames_split_the_encoded_entry_into_chunks_of_the_chunk_size() {
        let encoded: Vec<u8> = (0..=10u8).collect();

        let chunks = frame_chunks(encoded.clone(), 4).await;
        assert_eq!(
            chunks,
            vec![vec![0, 1, 2, 3], vec![4, 5, 6, 7], vec![8, 9, 10]]
        );

        let chunks = frame_chunks(encoded[..8].to_vec(), 4).await;
        assert_eq!(chunks, vec![vec![0, 1, 2, 3], vec![4, 5, 6, 7]]);

        assert!(frame_chunks(Vec::new(), 4).await.is_empty());
    }

    #[test]
    async fn oplog_entry_frames_hold_the_admission_until_the_stream_is_dropped() {
        let reads = Arc::new(Semaphore::new(1));
        let admission = reads.clone().acquire_owned().await.unwrap();
        let mut frames = Box::pin(oplog_entry_frames(vec![0; 12], 4, admission));

        assert!(frames.next().await.is_some());
        assert_eq!(reads.available_permits(), 0);

        drop(frames);
        assert_eq!(reads.available_permits(), 1);
    }
}
