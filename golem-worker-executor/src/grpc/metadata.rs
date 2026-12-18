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

use super::{
    AgentFilter, AgentMetadata, Cursor, EnvironmentId, GetRunningWorkersMetadataRequest,
    GetWorkersMetadataRequest, HasAll, HasRunningWorkerEnumerationService,
    HasWorkerEnumerationService, HashMap, Instrument, LastError, OplogErrorKind, ScanCursor,
    UpdateMode, UsesAllDeps, Worker, WorkerCtx, WorkerExecutorError, WorkerExecutorImpl,
    extract_owned_agent_id, golem, info_span, to_protobuf_resource_description,
};
use crate::model::public_oplog::with_expected_request;
use crate::services::{HasAgentTypesService, HasComponentService, HasOplogService};
use golem_common::model::agent::{AgentKey, ParsedAgentKey};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::type_id::TypeId;
use tracing::warn;

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static>
    WorkerExecutorImpl<Ctx, Svcs>
{
    pub(super) async fn get_agent_metadata_internal(
        &self,
        request: golem::workerexecutor::v1::GetAgentMetadataRequest,
    ) -> Result<
        (
            golem::worker::AgentMetadata,
            Option<OplogIndex>,
            Option<Vec<u8>>,
            Option<golem::workerexecutor::v1::StandaloneToolInput>,
        ),
        WorkerExecutorError,
    > {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let metadata = Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id)
            .await?
            .ok_or(WorkerExecutorError::worker_not_found(
                owned_agent_id.agent_id(),
            ))?;

        let retained_start = if request.include_retained_start {
            Some(
                self.oplog_service()
                    .retention(&owned_agent_id, metadata.agent_mode)
                    .await?
                    .start(),
            )
        } else {
            None
        };
        let last_error_and_retry_count = Ctx::get_last_error_and_retry_count(
            self,
            &owned_agent_id,
            metadata.agent_mode,
            &metadata.last_known_status,
        )
        .await?;

        let standalone_tool = metadata
            .standalone_tool
            .as_ref()
            .map(golem_common::serialization::serialize)
            .transpose()
            .map_err(WorkerExecutorError::runtime)?;
        let standalone_tool_input = if let Some(evidence_request) = &request.accepted_tool_input {
            let pin = metadata.standalone_tool.as_ref().ok_or_else(|| {
                WorkerExecutorError::invalid_request(
                    "accepted tool input requires a standalone owner",
                )
            })?;
            if evidence_request.agent_fingerprint != Some(metadata.fingerprint.0.into())
                || evidence_request.invocation_id != Some(pin.invocation_id.0.into())
            {
                return Err(WorkerExecutorError::worker_not_found(
                    owned_agent_id.agent_id(),
                ));
            }
            let (worker, _lease) = Worker::<Ctx>::get_exact_existing_suspended_for_response(
                self,
                &owned_agent_id,
                Some(metadata.fingerprint),
            )
            .await?;
            match worker
                .accepted_invocation_payload(&pin.invocation_id)
                .await?
            {
                Some(golem_common::model::agent::AgentInvocationPayload::ExternalTool {
                    tool_name,
                    command_path,
                    input,
                    activation,
                    stdin,
                    caller,
                    ..
                }) if tool_name == pin.tool_name
                    && command_path == pin.command_path
                    && *activation == pin.activation
                    && caller == pin.caller =>
                {
                    Some(golem::workerexecutor::v1::StandaloneToolInput {
                        agent_id: Some(owned_agent_id.agent_id.into()),
                        environment_id: Some(owned_agent_id.environment_id.into()),
                        agent_fingerprint: Some(metadata.fingerprint.0.into()),
                        invocation_id: Some(pin.invocation_id.0.into()),
                        input: Some((*input).try_into().map_err(WorkerExecutorError::runtime)?),
                        stdin,
                    })
                }
                None => None,
                Some(_) => {
                    return Err(WorkerExecutorError::runtime(
                        "accepted tool invocation payload does not match its standalone pin",
                    ));
                }
            }
        } else {
            None
        };
        let metadata = self.with_expected_requests(metadata).await;
        Ok((
            Self::create_proto_metadata(metadata, last_error_and_retry_count)?,
            retained_start,
            standalone_tool,
            standalone_tool_input,
        ))
    }

    /// Resolves a key to the current agent that owns it. It never creates an agent. An agent at
    /// the ID that the key derives with another key is a collision, not an absent agent, so a
    /// caller never mistakes it for a free key.
    pub(super) async fn lookup_agent_internal(
        &self,
        request: golem::workerexecutor::v1::LookupAgentRequest,
    ) -> Result<Option<golem::workerexecutor::v1::LookedUpAgent>, WorkerExecutorError> {
        Self::validate_auth_ctx(&request.auth_ctx)?;
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or(WorkerExecutorError::invalid_request(
                "environment_id not found",
            ))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        let component_id = request
            .component_id
            .ok_or(WorkerExecutorError::invalid_request(
                "component_id not found",
            ))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        let key: ParsedAgentKey = AgentKey::try_from(
            request
                .key
                .ok_or(WorkerExecutorError::invalid_request("key not found"))?,
        )
        .map_err(WorkerExecutorError::invalid_request)?
        .into();
        let resolved = crate::worker::target::resolve_key(
            self.component_service().as_ref(),
            self.agent_types().as_ref(),
            environment_id,
            component_id,
            key,
        )
        .await?;
        let owned_agent_id = resolved.owned_agent_id;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let Some(metadata) = Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id).await?
        else {
            return Ok(None);
        };
        let requested_key = resolved
            .new_owner
            .as_ref()
            .and_then(|owner| owner.canonical_key(metadata.agent_mode));
        if metadata.canonical_key != requested_key {
            return Err(WorkerExecutorError::AgentKeyCollision {
                agent_id: owned_agent_id.agent_id,
                requested_key: requested_key.unwrap_or_default(),
            });
        }
        Ok(Some(golem::workerexecutor::v1::LookedUpAgent {
            agent_id: Some(owned_agent_id.agent_id.into()),
            agent_fingerprint: Some(metadata.fingerprint.0.into()),
        }))
    }

    pub(super) async fn get_running_workers_metadata_internal(
        &self,
        request: GetRunningWorkersMetadataRequest,
    ) -> Result<Vec<golem::worker::AgentMetadata>, WorkerExecutorError> {
        let type_id = TypeId::try_from(request.type_id)
            .map_err(|_| WorkerExecutorError::invalid_request("Invalid type id"))?;
        let environment_id: EnvironmentId = request
            .environment_id
            .and_then(|t| t.try_into().ok())
            .ok_or(WorkerExecutorError::invalid_request(
                "Invalid environment id",
            ))?;

        let filter = request.filter.map(validated_filter).transpose()?;

        let workers = self
            .running_worker_enumeration_service()
            .get(&environment_id, type_id, filter)
            .await?;

        workers
            .into_iter()
            .map(|metadata| Self::create_proto_metadata(metadata, None))
            .collect()
    }

    pub(super) async fn get_workers_metadata_internal(
        &self,
        request: GetWorkersMetadataRequest,
    ) -> Result<
        (
            Option<Cursor>,
            Vec<golem::worker::AgentMetadata>,
            Option<golem::workerexecutor::v1::PageScanGrant>,
        ),
        WorkerExecutorError,
    > {
        let type_id = TypeId::try_from(request.type_id)
            .map_err(|_| WorkerExecutorError::invalid_request("Invalid type id"))?;

        let environment_id: EnvironmentId = request
            .environment_id
            .and_then(|t| t.try_into().ok())
            .ok_or(WorkerExecutorError::invalid_request("Invalid project id"))?;

        let filter = request.filter.map(validated_filter).transpose()?;

        let listing = self
            .worker_enumeration_service()
            .get(
                &environment_id,
                type_id,
                filter,
                request.cursor.map(ScanCursor::from).unwrap_or_default(),
                request.count,
                request.precise,
                request.page_scan.map(Into::into),
            )
            .instrument(info_span!("enumerate_workers"))
            .await?;

        let mut result = Vec::new();

        for worker_metadata in listing.agents {
            let owned_agent_id = worker_metadata.owned_agent_id();
            // An agent whose error history does not read is listed with its status and no last
            // error. The other agents of the page are not affected.
            let last_error_and_retry_count = match Ctx::get_last_error_and_retry_count(
                self,
                &owned_agent_id,
                worker_metadata.agent_mode,
                &worker_metadata.last_known_status,
            )
            .await
            {
                Ok(last_error) => last_error,
                Err(unreadable) => {
                    warn!(
                        agent_id = %owned_agent_id,
                        transient = unreadable.is_transient(),
                        "The last error of the agent does not read; listing the agent without it"
                    );
                    None
                }
            };
            let worker_metadata = self.with_expected_requests(worker_metadata).await;
            let metadata =
                Self::create_proto_metadata(worker_metadata, last_error_and_retry_count)?;
            result.push(metadata);
        }

        Ok((
            listing.cursor.map(Cursor::from),
            result,
            listing.page_scan.map(Into::into),
        ))
    }

    /// `metadata` with the request of the expected call of each failed update's divergence,
    /// read from the recorded `Start` as the public oplog reads it.
    async fn with_expected_requests(&self, mut metadata: AgentMetadata) -> AgentMetadata {
        let owned_agent_id = metadata.owned_agent_id();
        let agent_mode = metadata.agent_mode;
        for failed_update in &mut metadata.last_known_status.failed_updates {
            if let Some(divergence) = failed_update.divergence.take() {
                failed_update.divergence = Some(
                    with_expected_request(
                        divergence,
                        &self.oplog_service(),
                        &owned_agent_id,
                        agent_mode,
                    )
                    .await,
                );
            }
        }
        metadata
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

        let origin = metadata.origin();
        let latest_status = metadata.last_known_status;
        let reported_status = latest_status.reported_status();
        let underlying_status = latest_status.underlying_status();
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
                        failure_class: failed_update.failure_class.proto_number(),
                        divergence: failed_update
                            .divergence
                            .clone()
                            .map(|divergence| (*divergence).into_proto_keeping_structure()),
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
            origin: i32::from(origin),
            agent_id: Some(metadata.agent_id.into()),
            owner_kind: metadata.owner_kind.into(),
            agent_type_name: metadata.agent_type_name.map(|name| name.0),
            canonical_key: metadata.canonical_key,
            constructor_parameters: metadata.constructor_parameters,
            component_id: metadata.component_id.map(Into::into),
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
            status: Into::<golem::worker::AgentStatus>::into(reported_status).into(),
            underlying_status: underlying_status
                .map(|status| Into::<golem::worker::AgentStatus>::into(status).into()),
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
            state_oplog_idx: u64::from(latest_status.state_oplog_idx),
            fingerprint: Some(metadata.fingerprint.0.into()),
        })
    }
}

/// prost bounds the nesting of the decoded filter, so its conversion and `validated` recurse a
/// bounded number of times.
fn validated_filter(
    filter: golem::worker::AgentFilter,
) -> Result<AgentFilter, WorkerExecutorError> {
    AgentFilter::try_from(filter)
        .and_then(AgentFilter::validated)
        .map_err(WorkerExecutorError::invalid_request)
}
