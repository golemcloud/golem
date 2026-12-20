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
    AgentFingerprint, GetAgentLogRequest, GetAgentLogResponse, GetOplogEntryRequest,
    GetOplogEntryResponse, GetOplogRequest, GetOplogResponse, HasAll, HasComponentService,
    HasOplogService, HasWorkerService, LOG_PAGE_CURSOR_QUERY, OplogIndex, OwnedAgentId,
    OwnedSemaphorePermit, PublicOplogPageLimits, SearchOplogRequest, SearchOplogResponse, Status,
    Stream, UsesAllDeps, WorkerCtx, WorkerExecutorError, WorkerExecutorImpl,
    check_oplog_cursor_query, extract_owned_agent_id, get_public_log_page, get_public_oplog_page,
    get_public_oplog_range_page, golem, min, oplog_page_cursor, oplog_page_start,
    oplog_range_allowance, read_public_oplog_entry_within, search_public_oplog_page,
};
use crate::services::worker::ResolvedAgentIdentity;
use crate::worker::status::cached_component_revision_at;
use golem_common::base_model::caller::ClaimVisibility;
use golem_common::model::oplog::OplogRevisionScan;

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static>
    WorkerExecutorImpl<Ctx, Svcs>
{
    /// Limits of an oplog page that this executor returns to a remote caller. They keep the
    /// page below the gRPC message size limit; `GetOplogEntry` returns the omitted entries. A
    /// page of no entries is refused: its cursor would point to where it started, and a caller
    /// that follows cursors would never end.
    fn oplog_query_limits(
        &self,
        requested_count: u64,
    ) -> Result<PublicOplogPageLimits, WorkerExecutorError> {
        if requested_count == 0 {
            return Err(WorkerExecutorError::invalid_request(
                "the count of an oplog page must be at least 1",
            ));
        }
        let limits = &self.services.config().limits;
        Ok(PublicOplogPageLimits {
            count: min(
                requested_count as usize,
                limits.max_oplog_query_pages_size.get(),
            ),
            max_bytes: limits.max_oplog_query_page_bytes,
            max_entry_bytes: limits.max_inline_oplog_entry_size,
        })
    }

    /// The identity of the agent whose oplog a read reads. A read of an agent that does not exist
    /// fails as not found. A read that names the fingerprint of the incarnation that its caller
    /// authorized also fails as not found when the agent is another incarnation, as a management
    /// call does: the agent may have been deleted, and created again under the same ID, after the
    /// caller checked it.
    async fn read_identity(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<golem_schema::proto::golem::common::Uuid>,
    ) -> Result<ResolvedAgentIdentity, WorkerExecutorError> {
        let not_found = || WorkerExecutorError::worker_not_found(owned_agent_id.agent_id());
        let identity = self
            .worker_service()
            .resolve_agent_identity(owned_agent_id)
            .await?
            .ok_or_else(not_found)?;
        if expected_fingerprint
            .is_some_and(|expected| AgentFingerprint(expected.into()) != identity.fingerprint)
        {
            return Err(not_found());
        }
        Ok(identity)
    }

    /// The result of a read of the oplog of the incarnation `fingerprint`, or not found when the
    /// agent is no longer that incarnation after the read. The storage of an oplog does not name
    /// the incarnation, so a read that the deletion of the agent, and its creation again under the
    /// same ID, overtook can read entries of the new incarnation, or fail on the deleted oplog. A
    /// fingerprint names one incarnation only, so when the agent is still that incarnation after
    /// the read, every entry that the read read is of it, and an error of the read is its own.
    async fn confirmed<T>(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        read: impl Future<Output = Result<T, WorkerExecutorError>>,
    ) -> Result<T, WorkerExecutorError> {
        let read = read.await;
        self.read_identity(owned_agent_id, Some(fingerprint.0.into()))
            .await?;
        read
    }

    pub(super) async fn get_oplog_internal(
        &self,
        request: GetOplogRequest,
    ) -> Result<GetOplogResponse, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        let cursor = request.cursor.map(Into::into);

        let component_service = self.component_service();
        let identity = self
            .read_identity(&owned_agent_id, request.expected_fingerprint)
            .await?;
        check_oplog_cursor_query(&owned_agent_id, identity.fingerprint, cursor.as_ref(), None)?;
        let agent_mode = identity.agent_mode;
        let agent_type_name = &identity.create_parameters().agent_type_name;

        let limits = self.oplog_query_limits(request.count)?;
        let claims = ClaimVisibility::from_protobuf(request.claims)
            .map_err(WorkerExecutorError::invalid_request)?;
        let retention = self
            .oplog_service()
            .retention(&owned_agent_id, agent_mode)
            .await?;
        if let Some(to) = request.to_oplog_index {
            let allowance = oplog_range_allowance(
                request.scan_allowance.map(Into::into),
                self.services.config().limits.scan_budget,
            );
            let page = self
                .confirmed(
                    &owned_agent_id,
                    identity.fingerprint,
                    get_public_oplog_range_page(
                        component_service,
                        self.oplog_service(),
                        &owned_agent_id,
                        agent_mode,
                        retention,
                        identity.create_parameters().component_id,
                        identity.create_parameters().owner_kind,
                        agent_type_name.as_ref(),
                        identity.fingerprint,
                        cursor,
                        request.from_oplog_index.map(OplogIndex::from_u64),
                        OplogIndex::from_u64(to),
                        limits,
                        allowance,
                        claims,
                    ),
                )
                .await?;
            return Ok(GetOplogResponse {
                result: Some(
                    golem::workerexecutor::v1::get_oplog_response::Result::Success(
                        golem::workerexecutor::v1::GetOplogSuccessResponse {
                            entries: page.entries,
                            next: page.next.map(Into::into),
                            first_index_in_chunk: page.first_index_in_chunk.into(),
                            last_index: page.last_index.into(),
                            scan: Some(page.scan.into()),
                        },
                    ),
                ),
            });
        }
        let chunk = self
            .confirmed(&owned_agent_id, identity.fingerprint, async {
                let (start, start_component_revision) = oplog_page_start(
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    retention,
                    cursor,
                    request.from_oplog_index.map(OplogIndex::from_u64),
                )
                .await?;
                get_public_oplog_page(
                    component_service,
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    retention,
                    identity.create_parameters().component_id,
                    identity.create_parameters().owner_kind,
                    agent_type_name.as_ref(),
                    start_component_revision,
                    start,
                    limits,
                    claims,
                )
                .await
            })
            .await?;

        let next = oplog_page_cursor(
            chunk.next_oplog_index,
            chunk.current_component_revision,
            chunk.last_index,
            identity.fingerprint,
            None,
        )
        .map(Into::into);

        Ok(GetOplogResponse {
            result: Some(
                golem::workerexecutor::v1::get_oplog_response::Result::Success(
                    golem::workerexecutor::v1::GetOplogSuccessResponse {
                        entries: chunk.entries,
                        next,
                        first_index_in_chunk: chunk.first_index_in_chunk.into(),
                        last_index: chunk.last_index.into(),
                        scan: None,
                    },
                ),
            ),
        })
    }

    pub(super) async fn get_oplog_entry_internal(
        &self,
        request: GetOplogEntryRequest,
    ) -> Result<
        (
            golem::workerexecutor::v1::OplogEntryScan,
            Option<Vec<u8>>,
            OwnedSemaphorePermit,
        ),
        WorkerExecutorError,
    > {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;
        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;

        let identity = self
            .read_identity(&owned_agent_id, request.expected_fingerprint)
            .await?;
        let agent_type_name = &identity.create_parameters().agent_type_name;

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
        let oplog_index = OplogIndex::from_u64(request.oplog_index);
        // Without a revision from a page, the `Create` entry decodes with its own revision, and
        // another entry with the cached status when it covers the entries before the entry.
        // Otherwise the read scans the retained entries before the entry, after it checked the
        // index. The read never recomputes the status, which can read below the retained start.
        let component_revision = match component_revision {
            Some(component_revision) => Some(component_revision),
            None if oplog_index <= OplogIndex::INITIAL => {
                Some(identity.create_parameters().component_revision)
            }
            None => self
                .worker_service()
                .read_cached_status(&owned_agent_id, identity.fingerprint, identity.agent_mode)
                .await?
                .and_then(|status| {
                    cached_component_revision_at(
                        &status,
                        identity.create_parameters().component_revision,
                        oplog_index,
                    )
                }),
        };
        let resume = request
            .revision_scan
            .map(OplogRevisionScan::try_from)
            .transpose()
            .map_err(WorkerExecutorError::invalid_request)?;
        let allowance = oplog_range_allowance(
            request.scan_allowance.map(Into::into),
            self.services.config().limits.scan_budget,
        );
        let read = self
            .confirmed(
                &owned_agent_id,
                identity.fingerprint,
                read_public_oplog_entry_within(
                    self.component_service(),
                    self.oplog_service(),
                    &owned_agent_id,
                    identity.agent_mode,
                    identity.create_parameters().component_id,
                    identity.create_parameters().owner_kind,
                    agent_type_name.as_ref(),
                    oplog_index,
                    component_revision,
                    resume,
                    allowance,
                    ClaimVisibility::from_protobuf(request.claims)
                        .map_err(WorkerExecutorError::invalid_request)?,
                ),
            )
            .await?;
        let scan = golem::workerexecutor::v1::OplogEntryScan {
            revision_scan: Some(read.revision_scan.into()),
            scan: Some(read.scan.into()),
        };
        let encoded = read
            .entry
            .map(|entry| {
                let entry: golem::worker::OplogEntryWithIndex =
                    entry.try_into().map_err(WorkerExecutorError::unknown)?;
                Ok::<_, WorkerExecutorError>(prost::Message::encode_to_vec(&entry))
            })
            .transpose()?;
        Ok((scan, encoded, admission))
    }

    pub(super) async fn search_oplog_internal(
        &self,
        request: SearchOplogRequest,
    ) -> Result<SearchOplogResponse, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        let cursor = request.cursor.map(Into::into);

        let component_service = self.component_service();
        let identity = self
            .read_identity(&owned_agent_id, request.expected_fingerprint)
            .await?;
        check_oplog_cursor_query(
            &owned_agent_id,
            identity.fingerprint,
            cursor.as_ref(),
            Some(&request.query),
        )?;
        let agent_mode = identity.agent_mode;
        let agent_type_name = &identity.create_parameters().agent_type_name;

        let limits = self.oplog_query_limits(request.count)?;
        let claims = ClaimVisibility::from_protobuf(request.claims)
            .map_err(WorkerExecutorError::invalid_request)?;
        let retention = self
            .oplog_service()
            .retention(&owned_agent_id, agent_mode)
            .await?;
        let chunk = self
            .confirmed(&owned_agent_id, identity.fingerprint, async {
                let (start, start_component_revision) = oplog_page_start(
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    retention,
                    cursor,
                    None,
                )
                .await?;
                search_public_oplog_page(
                    component_service,
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    retention,
                    identity.create_parameters().component_id,
                    identity.create_parameters().owner_kind,
                    agent_type_name.as_ref(),
                    start_component_revision,
                    start,
                    limits,
                    &request.query,
                    self.services.config().limits.scan_budget,
                    claims,
                )
                .await
            })
            .await?;

        let next = oplog_page_cursor(
            chunk.next_oplog_index,
            chunk.current_component_revision,
            chunk.last_index,
            identity.fingerprint,
            Some(&request.query),
        )
        .map(Into::into);

        Ok(SearchOplogResponse {
            result: Some(
                golem::workerexecutor::v1::search_oplog_response::Result::Success(
                    golem::workerexecutor::v1::SearchOplogSuccessResponse {
                        entries: chunk.entries,
                        next,
                        last_index: chunk.last_index.into(),
                    },
                ),
            ),
        })
    }

    /// Reads a page of the agent's recorded output, its `Log` entries, with the scan budget of a
    /// search. The read uses only the oplog and the agent's identity, so it never loads the
    /// agent: it reads a running, an unloaded and a failed agent alike.
    pub(super) async fn get_agent_log_internal(
        &self,
        request: GetAgentLogRequest,
    ) -> Result<GetAgentLogResponse, WorkerExecutorError> {
        let owned_agent_id =
            extract_owned_agent_id(&request, |r| &r.agent_id, |r| &r.environment_id)?;

        self.ensure_worker_belongs_to_this_executor(&owned_agent_id)?;
        let cursor = request.cursor.map(Into::into);

        let identity = self
            .read_identity(&owned_agent_id, request.expected_fingerprint)
            .await?;
        check_oplog_cursor_query(
            &owned_agent_id,
            identity.fingerprint,
            cursor.as_ref(),
            Some(LOG_PAGE_CURSOR_QUERY),
        )?;
        let agent_mode = identity.agent_mode;

        let limits = self.oplog_query_limits(request.count)?;
        let retention = self
            .oplog_service()
            .retention(&owned_agent_id, agent_mode)
            .await?;
        let page = self
            .confirmed(&owned_agent_id, identity.fingerprint, async {
                let (start, start_component_revision) = oplog_page_start(
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    retention,
                    cursor,
                    None,
                )
                .await?;
                get_public_log_page(
                    self.component_service(),
                    self.oplog_service(),
                    &owned_agent_id,
                    agent_mode,
                    retention,
                    identity.create_parameters().component_id,
                    identity.create_parameters().owner_kind,
                    identity.create_parameters().agent_type_name.as_ref(),
                    start_component_revision,
                    start,
                    limits,
                    self.services.config().limits.scan_budget,
                )
                .await
            })
            .await?;

        let next = oplog_page_cursor(
            page.next_oplog_index,
            page.current_component_revision,
            page.last_index,
            identity.fingerprint,
            Some(LOG_PAGE_CURSOR_QUERY),
        )
        .map(Into::into);

        Ok(GetAgentLogResponse {
            result: Some(
                golem::workerexecutor::v1::get_agent_log_response::Result::Success(
                    golem::workerexecutor::v1::SearchOplogSuccessResponse {
                        entries: page.entries,
                        next,
                        last_index: page.last_index.into(),
                    },
                ),
            ),
        })
    }
}

/// The size of the chunks in which `GetOplogEntry` sends an encoded oplog entry.
pub(super) const OPLOG_ENTRY_CHUNK_SIZE: usize = 4 * 1024 * 1024;

/// The `GetOplogEntry` frames of a read: the `scan` frame, then the encoded oplog entry, if the
/// read has one, in chunk frames. The stream owns the encoded entry and copies a chunk out of it
/// only when the frame is polled. It also owns `admission`, which it releases when it is dropped:
/// after the last frame, or when the caller cancels.
pub(super) fn oplog_entry_frames<A: Send + 'static>(
    scan: golem::workerexecutor::v1::OplogEntryScan,
    encoded: Option<Vec<u8>>,
    chunk_size: usize,
    admission: A,
) -> impl Stream<Item = Result<GetOplogEntryResponse, Status>> + Send + 'static {
    use golem::workerexecutor::v1::get_oplog_entry_response::Result as Frame;
    let encoded = encoded.unwrap_or_default();
    let len = encoded.len();
    let scan = futures::stream::iter([Ok(GetOplogEntryResponse {
        result: Some(Frame::Scan(scan)),
    })]);
    let chunks = futures::stream::iter((0..len).step_by(chunk_size).map(move |start| {
        let _admission = &admission;
        let end = (start + chunk_size).min(len);
        Ok(GetOplogEntryResponse {
            result: Some(Frame::Chunk(encoded[start..end].to_vec())),
        })
    }));
    futures::StreamExt::chain(scan, chunks)
}
