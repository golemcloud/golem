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

use super::invocation::CanStartWorker as _;
use super::{
    AgentMode, AgentStatus, CanonicalFilePath, FileByteSelection, FileReadError, FileReadResponse,
    GetFileContentsRequest, GetFileSystemNodeRequest, GetFileSystemNodeResponse,
    GetFileSystemNodeResult, HasActiveAgents, HasAll, UsesAllDeps, WorkerCtx, WorkerExecutorError,
    WorkerExecutorImpl, golem, validate_file_read_path,
};
use crate::services::agent_filesystem::SnapshotReadFailure;
use crate::worker::Worker;
use golem_common::base_model::RESERVED_TYPE_TAG;
use golem_common::model::filesystem::{FileReadMode, FileReadSource};
use std::sync::Arc;

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static>
    WorkerExecutorImpl<Ctx, Svcs>
{
    pub(super) async fn get_file_system_node_internal(
        &self,
        request: GetFileSystemNodeRequest,
    ) -> Result<GetFileSystemNodeResponse, WorkerExecutorError> {
        Self::validate_auth_ctx(&request.auth_ctx)?;

        let path = CanonicalFilePath::from_abs_str(&request.path)
            .map_err(|e| WorkerExecutorError::invalid_request(format!("Invalid path: {e}")))?;

        let result = match self.get_existing_running(&request).await {
            Ok(worker) => {
                Self::not_found_if_deleting(&worker, worker.get_file_system_node(path).await).await
            }
            Err(error) => Err(error),
        };
        let result = match result {
            Ok(result) => result,
            Err(WorkerExecutorError::AgentNotFound { .. }) => GetFileSystemNodeResult::NotFound,
            Err(error) => return Err(error),
        };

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

    pub(super) async fn get_file_contents_internal(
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
        let mode =
            FileReadMode::try_from(request.mode).map_err(WorkerExecutorError::invalid_request)?;
        if mode != FileReadMode::Live
            && let Some(result) = self
                .read_file_without_start(&request, mode, &path, selection)
                .await?
        {
            return Ok(result);
        }
        let worker = self.get_existing_running(&request).await?;
        match worker.read_file(path, selection).await {
            Err(FileReadError::Lifecycle) if worker.answers_as_deleted().await => {
                Err(WorkerExecutorError::worker_not_found(worker.agent_id()))
            }
            result => Ok(result),
        }
    }

    /// Reads the file of an unloaded or failed agent in `mode` without a start: from the filesystem
    /// snapshot that a start restores now, which is not the agent's live files. A read in
    /// `NewestSnapshot` mode does this for an agent that can run, and a read in either mode for an
    /// agent that failed or exited, which gives `FilesNotReconstructible` without a snapshot. A
    /// failed or exited ephemeral agent always gives `FilesNotReconstructible`. `None` leaves the
    /// read to the live files, which a start loads: the agent is starting, it is loaded and has not
    /// failed, it is reserved, it is ephemeral and has not failed, it can run and has no snapshot
    /// to read, or it is never-live, which the start refuses. A failed agent can stay loaded, but
    /// its instance refuses all work. As a start does, the read skips a periodic record whose
    /// snapshot the store cannot restore and selects again; the skip holds for this read only.
    async fn read_file_without_start(
        &self,
        request: &GetFileContentsRequest,
        mode: FileReadMode,
        path: &CanonicalFilePath,
        selection: FileByteSelection,
    ) -> Result<Option<Result<FileReadResponse, FileReadError>>, WorkerExecutorError> {
        request.caller()?;
        let resolved = self.resolve_request_target(request).await?;
        let owned_agent_id = resolved.owned_agent_id;
        if owned_agent_id.agent_id.type_tag() == RESERVED_TYPE_TAG {
            return Ok(None);
        }
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        if let Some(worker) = self.ensure_not_being_deleted(&owned_agent_id).await?
            && (worker.pending_startup_attempt().is_some()
                || (worker.is_loaded().await
                    && !has_failed(
                        Self::not_found_if_deleting(
                            &worker,
                            worker.try_get_last_known_status().await,
                        )
                        .await?
                        .status,
                    )))
        {
            return Ok(None);
        }
        let metadata = Worker::<Ctx>::get_latest_metadata(self, &owned_agent_id)
            .await?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()))?;
        if let Some(owner) = &resolved.new_owner {
            owner.ensure_owns_key(
                owned_agent_id.agent_id,
                metadata.agent_mode,
                metadata.canonical_key.as_deref(),
            )?;
        }
        let worker = Worker::get_exact_existing_suspended(self, &owned_agent_id).await?;
        if metadata.agent_mode == AgentMode::Ephemeral {
            // An ephemeral agent does not start from a snapshot, and a failed one never runs again.
            let status =
                Self::not_found_if_deleting(&worker, worker.try_get_last_known_status().await)
                    .await?;
            return Ok(
                has_failed(status.status).then_some(Err(FileReadError::FilesNotReconstructible))
            );
        }
        Self::not_found_if_deleting(
            &worker,
            worker
                .ensure_inspection_may_start(resolved.new_owner.as_ref())
                .await,
        )
        .await?;
        let status =
            Self::not_found_if_deleting(&worker, worker.try_get_last_known_status().await).await?;
        let failed = has_failed(status.status);
        if status.never_live
            || worker.pending_startup_attempt().is_some()
            || (!failed && (mode == FileReadMode::Latest || worker.is_loaded().await))
        {
            return Ok(None);
        }
        let mut unavailable = Vec::new();
        loop {
            let snapshot = Self::not_found_if_deleting(
                &worker,
                worker
                    .filesystem_snapshot_of_start(&status, &unavailable)
                    .await,
            )
            .await?;
            let Some(snapshot) = snapshot else {
                return Ok(failed.then_some(Err(FileReadError::FilesNotReconstructible)));
            };
            let result = self
                .active_agents()
                .agent_filesystems()
                .read_snapshot_file(
                    owned_agent_id.environment_id,
                    Arc::new(snapshot.restore),
                    FileReadSource::Snapshot {
                        index: snapshot.index,
                    },
                    path.as_abs_str(),
                    selection,
                )
                .await;
            match result {
                Err(
                    SnapshotReadFailure::Restore
                    | SnapshotReadFailure::Read(FileReadError::Storage | FileReadError::Lifecycle),
                ) if worker.answers_as_deleted().await => {
                    return Err(WorkerExecutorError::worker_not_found(worker.agent_id()));
                }
                // A start skips a periodic record that it cannot restore, and selects again.
                Err(SnapshotReadFailure::Restore)
                    if snapshot.periodic && unavailable.len() < MOST_SKIPPED_SNAPSHOT_READS =>
                {
                    unavailable.push(snapshot.index);
                }
                result => {
                    return Ok(Some(result.map_err(|failure| match failure {
                        SnapshotReadFailure::Read(error) => error,
                        SnapshotReadFailure::Restore => FileReadError::Storage,
                    })));
                }
            }
        }
    }
}

/// The most periodic records that one read from a filesystem snapshot skips because the store
/// cannot restore them.
const MOST_SKIPPED_SNAPSHOT_READS: usize = 8;

/// The agent failed or exited, so it cannot be loaded and has no live files to read. Its resident
/// instance, if any, refuses all work.
fn has_failed(status: AgentStatus) -> bool {
    matches!(status, AgentStatus::Failed | AgentStatus::Exited)
}
