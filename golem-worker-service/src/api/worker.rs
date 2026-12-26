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

use super::common::ApiEndpointError;
use crate::config::WebSocketTransportLimits;
use crate::metrics::{ActiveHttpApiStream, HttpApiStreamKind};
use crate::service::auth::AuthService;
use crate::service::worker::ConnectWorkerStream;
use crate::service::worker::{
    OplogRangeRead, RequestOrigin, WorkerService, WorkerServiceError, proxy_worker_connection,
};
use futures::StreamExt;
use futures::TryStreamExt;
use golem_common::base_model::api;
use golem_common::base_model::path::unescape_file_path;
use golem_common::model::agent::{AgentMetadataDto, RevertWorkerTarget};
use golem_common::model::auth::TokenSecret;
use golem_common::model::caller::ClaimVisibility;
use golem_common::model::card::StoredCard;
use golem_common::model::component::{CanonicalFilePath, ComponentRevision, PluginPriority};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::filesystem::{FileReadError, FileReadMode};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::oplog::{OplogCursor, OplogScanAllowance};
use golem_common::model::oplog::{
    OplogInclude, OplogRevisionScan, PublicOplogEntryRead, PublicOplogPageEntry,
};
use golem_common::model::{AgentFingerprint, AgentId, OwnedAgentId, PromiseId};
use golem_service_base::api_tags::ApiTags;
use golem_service_base::model::auth::surface::Surface;
use golem_service_base::model::auth::{AuthCtx, GolemSecurityScheme, WrappedGolemSecuritySchema};
use golem_service_base::model::*;
use golem_service_base::poem::SerdeJson;
use golem_service_support::recorded_http_api_request;
use poem::Body;
use poem::web::websocket::{BoxWebSocketUpgraded, WebSocket};
use poem_openapi::param::{Path, Query};
use poem_openapi::payload::{Binary, Json};
use poem_openapi::*;
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument;

const WORKER_CONNECT_PING_INTERVAL: Duration = Duration::from_secs(30);
const WORKER_CONNECT_PING_TIMEOUT: Duration = Duration::from_secs(15);

type Result<T> = std::result::Result<T, ApiEndpointError>;

/// Management of one agent, named by its environment and its agent ID. Every endpoint takes an
/// optional `expectedFingerprint`: when it is set and the agent is another incarnation, the
/// request fails as not found.
pub struct WorkerApi {
    worker_service: Arc<WorkerService>,
    auth_service: Arc<dyn AuthService>,
    connect_websocket: WebSocketTransportLimits,
}

#[OpenApi(prefix_path = "/v1/runtime/envs", tag = ApiTags::Worker)]
impl WorkerApi {
    pub fn new(
        worker_service: Arc<WorkerService>,
        auth_service: Arc<dyn AuthService>,
        connect_websocket: WebSocketTransportLimits,
    ) -> Self {
        Self {
            worker_service,
            auth_service,
            connect_websocket,
        }
    }

    /// Delete an agent
    ///
    /// Interrupts and deletes an existing agent.
    #[oai(
        path = "/:environment_id/agents/:agent_id",
        method = "delete",
        operation_id = "delete_worker"
    )]
    async fn delete_worker(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<DeleteWorkerResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("delete_worker", agent_id = agent_id.to_string());

        let response = async {
            self.worker_service
                .delete(
                    &agent_id,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await?;
            Ok(Json(DeleteWorkerResponse {}))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Complete a promise
    ///
    /// Completes a promise with a given custom array of bytes.
    /// The promise must be previously created from within the agent, and its identifier (a combination of an agent ID, the agent's fingerprint and an oplogIdx) must be sent out to an external caller so it can use this endpoint to mark the promise completed.
    /// The data field is sent back to the agent, and it has no predefined meaning.
    #[oai(
        path = "/:environment_id/agents/:agent_id/complete",
        method = "post",
        operation_id = "complete_promise"
    )]
    async fn complete_promise(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        params: Json<CompleteParameters>,
        token: GolemSecurityScheme,
    ) -> Result<Json<bool>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let record =
            recorded_http_api_request!("complete_promise", agent_id = agent_id.0.to_string());

        let response = async {
            let CompleteParameters {
                oplog_idx,
                fingerprint,
                data,
            } = params.0;
            let promise_id = PromiseId {
                agent_id: agent_id.0,
                fingerprint,
                oplog_idx: OplogIndex::from_u64(oplog_idx),
            };
            let completed = self
                .worker_service
                .complete_promise(environment_id.0, promise_id, data, auth, Surface::Rest)
                .await?;
            Ok(Json(completed))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Simulate a crash of an agent
    ///
    /// Records a simulated crash in the agent's oplog and restarts the agent from its oplog, as
    /// after a real crash. The status of a durable agent does not change: a running invocation
    /// continues after the restart. An ephemeral agent cannot restart in process, so a simulated
    /// crash fails the invocation that it runs. A simulated crash of an agent that is not running,
    /// suspended or retrying changes nothing.
    #[oai(
        path = "/:environment_id/agents/:agent_id/simulate-crash",
        method = "post",
        operation_id = "simulate_crash"
    )]
    async fn simulate_crash(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<SimulateCrashResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("simulate_crash", agent_id = agent_id.to_string());

        let response = async {
            self.worker_service
                .simulate_crash(
                    &agent_id,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await?;
            Ok(Json(SimulateCrashResponse {}))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Get metadata of an agent
    ///
    /// Returns metadata about an existing agent:
    /// - `agentId` is the ID of the agent
    /// - `agentTypeName` is the agent's type
    /// - `env` is the provided map of environment variables passed to the agent
    /// - `componentRevision` is the revision of the component used by the agent
    /// - `retryCount` is the number of retries the agent did in case of a failure
    /// - `status` is the agent's current status, one of the following:
    ///     - `Running` if the agent is currently executing
    ///     - `Idle` if the agent is waiting for an invocation
    ///     - `Suspended` if the agent was running but is now waiting to be resumed by an event (such as end of a sleep, a promise, etc)
    ///     - `Interrupted` if Golem interrupted the agent, for example to clean up an unfinished HTTP request
    ///     - `Retrying` if the agent failed, and an automatic retry was scheduled for it
    ///     - `Failed` if the agent failed and there are no more retries scheduled for it
    ///     - `Exited` if the agent explicitly exited using the exit WASI function
    #[oai(
        path = "/:environment_id/agents/:agent_id",
        method = "get",
        operation_id = "get_worker_metadata"
    )]
    async fn get_worker_metadata(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<AgentMetadataDto>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record =
            recorded_http_api_request!("get_worker_metadata", agent_id = agent_id.to_string());

        let response = async {
            let mut response = self
                .worker_service
                .get_metadata(&agent_id, expected_fingerprint.0, auth, Surface::Rest)
                .await?;
            response.redact_host_managed_values_for_external();
            Ok(Json(response))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Resume an agent
    #[oai(
        path = "/:environment_id/agents/:agent_id/resume",
        method = "post",
        operation_id = "resume_worker"
    )]
    async fn resume_worker(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<ResumeResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("resume_worker", agent_id = agent_id.to_string());

        let response = async {
            self.worker_service
                .resume(
                    &agent_id,
                    false,
                    false,
                    expected_fingerprint.0,
                    None,
                    auth,
                    Surface::Rest,
                )
                .await?;
            Ok(Json(ResumeResponse {}))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Update an agent
    #[oai(
        path = "/:environment_id/agents/:agent_id/update",
        method = "post",
        operation_id = "update_worker"
    )]
    async fn update_worker(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        params: Json<UpdateWorkerRequest>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<UpdateWorkerResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("update_worker", agent_id = agent_id.to_string());

        let response = async {
            let update_attempt_index = self
                .worker_service
                .update(
                    &agent_id,
                    params.0.mode,
                    params.0.target_revision,
                    params.0.disable_wakeup,
                    expected_fingerprint.0,
                    // A REST request records its own caller as the requester.
                    None,
                    auth,
                    Surface::Rest,
                )
                .await?;
            Ok(Json(UpdateWorkerResponse {
                update_attempt_index: update_attempt_index.into(),
            }))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Get the oplog of an agent
    ///
    /// Each recorded invocation shows its caller: the principal that started the chain, the
    /// principal that made the call, and the tokens presented at the entry point. With
    /// `include=claims`, the users among the callers also show their verified claims.
    #[oai(
        path = "/:environment_id/agents/:agent_id/oplog",
        method = "get",
        operation_id = "get_oplog"
    )]
    #[allow(clippy::too_many_arguments)]
    async fn get_oplog(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        from: Query<Option<u64>>,
        count: Query<u64>,
        cursor: Query<Option<OplogCursor>>,
        query: Query<Option<String>>,
        include: Query<Option<OplogInclude>>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        /// The inclusive last index of a range read. Requires `from` and no `query`.
        to: Query<Option<u64>>,
        /// The remaining entry allowance of a range read. Goes with `scanMillis`.
        #[oai(name = "scanEntries")]
        scan_entries: Query<Option<u64>>,
        /// The remaining time allowance of a range read, in milliseconds.
        #[oai(name = "scanMillis")]
        scan_millis: Query<Option<u64>>,
        token: GolemSecurityScheme,
    ) -> Result<SerdeJson<GetOplogResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("get_oplog", agent_id = agent_id.to_string());

        let response = async {
            let range = oplog_range_read(
                from.0,
                query.0.as_deref(),
                to.0,
                scan_entries.0,
                scan_millis.0,
            )?;
            self.get_oplog_internal(
                agent_id,
                from.0,
                count.0,
                cursor.0,
                query.0,
                expected_fingerprint.0,
                range,
                ClaimVisibility::from_include(include.0),
                auth,
            )
            .await
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_oplog_internal(
        &self,
        agent_id: OwnedAgentId,
        from: Option<u64>,
        count: u64,
        cursor: Option<OplogCursor>,
        query: Option<String>,
        expected_fingerprint: Option<AgentFingerprint>,
        range: Option<OplogRangeRead>,
        claims: ClaimVisibility,
        auth: AuthCtx,
    ) -> Result<SerdeJson<GetOplogResponse>> {
        let mut response = match (from, query) {
            (Some(_), Some(_)) => {
                return Err(ApiEndpointError::bad_request(
                    api::error_code::INVALID_OPLOG_QUERY_PARAMS,
                    golem_common::safe(
                        "Cannot specify both the 'from' and the 'query' parameters".to_string(),
                    ),
                ));
            }
            (None, Some(query)) => {
                self.worker_service
                    .search_oplog(
                        &agent_id,
                        cursor,
                        count,
                        query,
                        expected_fingerprint,
                        claims,
                        auth,
                        Surface::Rest,
                    )
                    .await?
            }
            (from, None) => {
                self.worker_service
                    .get_oplog(
                        &agent_id,
                        from.map(OplogIndex::from_u64),
                        cursor,
                        count,
                        expected_fingerprint,
                        range,
                        claims,
                        auth,
                        Surface::Rest,
                    )
                    .await?
            }
        };

        for entry in &mut response.entries {
            if let PublicOplogPageEntry::Included(entry) = entry {
                entry.entry.redact_host_managed_values_for_external();
            }
        }

        Ok(SerdeJson(response))
    }

    /// Get one oplog entry of an agent
    ///
    /// Oplog pages omit entries whose encoded form is larger than a server limit, and describe
    /// them by their type, timestamp, size and component revision. This endpoint returns such an
    /// entry in full. Pass the component revision of the description to save the server from
    /// scanning the oplog for it. Without it, the server scans the oplog before the entry for the
    /// revision within a scan allowance: `scanEntries` and `scanMillis`, or else its configured
    /// allowance. When the scan spends the allowance, the response has no `entry`, `scan` has
    /// `exhausted` set, and `revisionScan` is where the scan stopped: pass it back as
    /// `revisionScan` to continue the scan, also for a read of a later entry. Otherwise
    /// `revisionScan` names the entry and the component revision that decodes it. With
    /// `include=claims`, the users among the callers also show their verified claims.
    #[oai(
        path = "/:environment_id/agents/:agent_id/oplog/:oplog_index",
        method = "get",
        operation_id = "get_oplog_entry"
    )]
    #[allow(clippy::too_many_arguments)]
    async fn get_oplog_entry(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        oplog_index: Path<u64>,
        component_revision: Query<Option<ComponentRevision>>,
        include: Query<Option<OplogInclude>>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        /// Where the scan for the component revision continues, as an earlier read of the same
        /// oplog gave it, in the string form `<index>-<revision>` of its `revisionScan`.
        #[oai(name = "revisionScan")]
        revision_scan: Query<Option<String>>,
        /// The remaining entry allowance of the scan. Goes with `scanMillis`.
        #[oai(name = "scanEntries")]
        scan_entries: Query<Option<u64>>,
        /// The remaining time allowance of the scan, in milliseconds.
        #[oai(name = "scanMillis")]
        scan_millis: Query<Option<u64>>,
        token: GolemSecurityScheme,
    ) -> Result<SerdeJson<PublicOplogEntryRead>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!(
            "get_oplog_entry",
            agent_id = agent_id.to_string(),
            oplog_index = oplog_index.0
        );

        let response = async {
            let allowance = scan_allowance(scan_entries.0, scan_millis.0)?;
            let revision_scan = parse_revision_scan(revision_scan.0.as_deref())?;
            let mut read = self
                .worker_service
                .get_oplog_entry(
                    &agent_id,
                    OplogIndex::from_u64(oplog_index.0),
                    component_revision.0,
                    revision_scan,
                    allowance,
                    expected_fingerprint.0,
                    ClaimVisibility::from_include(include.0),
                    auth,
                    Surface::Rest,
                )
                .await?;
            if let Some(entry) = &mut read.entry {
                entry.entry.redact_host_managed_values_for_external();
            }
            Ok(SerdeJson(read))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Get the recorded output of an agent
    ///
    /// Returns a page of the agent's recorded stdout, stderr and `wasi:logging` output: the `Log`
    /// entries of its oplog, in oplog order, from the retained start of the oplog. The read never
    /// loads the agent, so it also reads an unloaded or failed agent. It needs the permission to
    /// view the agent, and shows only the output and the invocation that wrote it, not the
    /// attribution or the trace context of the oplog entries. A page ends early when the
    /// server's scan budget ends the read, so a page with a cursor can have fewer entries, or
    /// none. Pass the cursor back for the next page. Pages omit large entries as oplog pages do.
    #[oai(
        path = "/:environment_id/agents/:agent_id/log",
        method = "get",
        operation_id = "get_agent_log"
    )]
    async fn get_agent_log(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        count: Query<u64>,
        cursor: Query<Option<OplogCursor>>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<SerdeJson<AgentLogPage>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("get_agent_log", agent_id = agent_id.to_string());

        let response = async {
            let response = self
                .worker_service
                .get_agent_log(
                    &agent_id,
                    cursor.0,
                    count.0,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                )
                .await?;
            Ok(SerdeJson(response))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// List files in an agent
    ///
    /// A loaded agent lists its live directory. An unloaded or failed agent lists the directory of
    /// its newest filesystem snapshot, as the capture of the snapshot saved it, without a start of
    /// the agent. Each listed file of a snapshot reads from the same snapshot. An unloaded agent
    /// without a snapshot is loaded and lists its live directory. A failed agent without a
    /// snapshot gives `AGENT_FILES_NOT_RECONSTRUCTIBLE`. With `latest`, an agent that can run is
    /// loaded and lists its live directory. The `source` field is `live`, or `snapshot` with the
    /// oplog index of the snapshot. A never-live agent, such as a sandbox fork, cannot run, so it
    /// lists like a failed agent in both modes, without a start.
    ///
    /// The file path and each listed name are in their escaped form: `\\` for a backslash, `\*`
    /// for an asterisk, `\n` and `\t`, and `\xNN` for each byte of another control character or
    /// of a name that is not UTF-8. A filesystem permission and the audit record name the escaped
    /// path. A path that no name escapes to, such as one with an unescaped `*`, and a path whose
    /// name is not UTF-8 give `VALIDATION_ERROR`.
    #[oai(
        path = "/:environment_id/agents/:agent_id/files/:file_name",
        method = "get",
        operation_id = "get_files"
    )]
    async fn get_file(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        file_name: Path<String>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        latest: Query<Option<bool>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<GetFilesResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("get_file", agent_id = agent_id.to_string());

        let response = async {
            let path = make_component_file_path(file_name.0)?;
            let mode = if latest.0.unwrap_or(false) {
                FileReadMode::Latest
            } else {
                FileReadMode::NewestSnapshot
            };
            let (source, nodes) = self
                .worker_service
                .get_file_system_node(
                    &agent_id,
                    path,
                    mode,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                )
                .await?;
            Ok(Json(GetFilesResponse {
                source: source.into(),
                nodes: nodes.into_iter().map(|n| n.into()).collect(),
            }))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Get the wallet (active permission cards) of an agent.
    ///
    /// Activates the agent if it is not already active.
    #[oai(
        path = "/:environment_id/agents/:agent_id/wallet",
        method = "get",
        operation_id = "get_agent_wallet"
    )]
    async fn get_agent_wallet(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<Vec<StoredCard>>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record =
            recorded_http_api_request!("get_agent_wallet", agent_id = agent_id.to_string());

        let response = self
            .worker_service
            .get_agent_wallet(&agent_id, expected_fingerprint.0, auth, Surface::Rest)
            .instrument(record.span.clone())
            .await
            .map_err(Into::into);

        record.result(response).map(Json)
    }

    /// Get contents of a file in an agent
    ///
    /// A loaded agent gives its live file. An unloaded or failed agent gives the file of its newest
    /// filesystem snapshot, as the capture of the snapshot saved it, without a start of the agent
    /// and without the initial files of the target revision of an update. An unloaded agent without
    /// a snapshot is loaded and gives its live file. A failed agent
    /// without a snapshot gives `AGENT_FILES_NOT_RECONSTRUCTIBLE`. With `latest`, an agent that can
    /// run is loaded and gives its live file. A never-live agent cannot run, so it reads like a
    /// failed agent in both modes, without a start. The `Golem-File-Source` header is `live` or
    /// `snapshot`; for `snapshot`, the `Golem-File-Snapshot-Index` header is the oplog index of
    /// the snapshot.
    ///
    /// The file path is in the escaped form of a listing: `\\` for a backslash, `\*` for an
    /// asterisk, `\n` and `\t`, and `\xNN` for each byte of another control character or of a
    /// name that is not UTF-8. A filesystem permission and the audit record name the escaped
    /// path. A path that no name escapes to, such as one with an unescaped `*`, and a path whose
    /// name is not UTF-8 give `VALIDATION_ERROR`.
    #[oai(
        path = "/:environment_id/agents/:agent_id/file-contents/:file_name",
        method = "get",
        operation_id = "get_file_content"
    )]
    async fn get_file_content(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        file_name: Path<String>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        latest: Query<Option<bool>>,
        token: GolemSecurityScheme,
    ) -> Result<FileContentResponse> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("get_files", agent_id = agent_id.to_string());

        let response = async {
            let path = make_component_file_path(file_name.0)?;
            let mode = if latest.0.unwrap_or(false) {
                FileReadMode::Latest
            } else {
                FileReadMode::NewestSnapshot
            };
            let (source, bytes) = self
                .worker_service
                .get_file_contents(
                    &agent_id,
                    path,
                    mode,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                )
                .await?;
            let body = Binary(Body::from_bytes_stream(
                bytes.map_err(|e| std::io::Error::other(e.to_string())),
            ));
            let (source, index) = source.header_values();
            Ok(FileContentResponse::Ok(body, source.to_string(), index))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Activate a plugin
    ///
    /// The plugin must be one of the installed plugins for the agent's current component revision.
    #[oai(
        path = "/:environment_id/agents/:agent_id/activate-plugin",
        method = "post",
        operation_id = "activate_plugin"
    )]
    async fn activate_plugin(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "plugin-priority")] plugin_priority: Query<PluginPriority>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<ActivatePluginResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!(
            "activate_plugin",
            agent_id = agent_id.to_string(),
            plugin_priority = plugin_priority.to_string()
        );

        let response = async {
            self.worker_service
                .activate_plugin(
                    &agent_id,
                    plugin_priority.0,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                )
                .await?;
            Ok(Json(ActivatePluginResponse {}))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Deactivate a plugin
    ///
    /// The plugin must be one of the installed plugins for the agent's current component revision.
    #[oai(
        path = "/:environment_id/agents/:agent_id/deactivate-plugin",
        method = "post",
        operation_id = "deactivate_plugin"
    )]
    async fn deactivate_plugin(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "plugin-priority")] plugin_priority: Query<PluginPriority>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<DeactivatePluginResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!(
            "deactivate_plugin",
            agent_id = agent_id.to_string(),
            plugin_priority = plugin_priority.to_string()
        );

        let response = async {
            self.worker_service
                .deactivate_plugin(
                    &agent_id,
                    plugin_priority.0,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                )
                .await?;
            Ok(Json(DeactivatePluginResponse {}))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Revert an agent
    ///
    /// Reverts an agent by undoing either the last few invocations or the last few recorded oplog entries.
    #[oai(
        path = "/:environment_id/agents/:agent_id/revert",
        method = "post",
        operation_id = "revert_worker"
    )]
    async fn revert_worker(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        target: Json<RevertWorkerTarget>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<RevertWorkerResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("revert_worker", agent_id = agent_id.to_string());

        let response = async {
            self.worker_service
                .revert_worker(
                    &agent_id,
                    target.0,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                    RequestOrigin::EntryPoint,
                )
                .await?;
            Ok(Json(RevertWorkerResponse {}))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Fork an agent
    ///
    /// Creates a new agent of the same type with the oplog of this agent up to the provided
    /// index, and returns the ID of the new agent.
    #[oai(
        path = "/:environment_id/agents/:agent_id/fork",
        method = "post",
        operation_id = "fork_worker"
    )]
    async fn fork_worker(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        request: Json<ForkWorkerRequest>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<ForkWorkerResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let record = recorded_http_api_request!("fork_worker", agent_id = agent_id.to_string());

        let response = async {
            let forked_agent_id = self
                .worker_service
                .fork_worker(
                    &agent_id,
                    None,
                    request.0.oplog_index_cutoff,
                    None,
                    expected_fingerprint.0,
                    auth,
                    Surface::Rest,
                )
                .await?;
            Ok(Json(ForkWorkerResponse {
                agent_id: forked_agent_id,
            }))
        }
        .instrument(record.span.clone())
        .await;

        record.result(response)
    }

    /// Connect to an agent using a websocket and stream events
    #[oai(
        path = "/:environment_id/agents/:agent_id/connect",
        method = "get",
        operation_id = "worker_connect"
    )]
    pub async fn worker_connect(
        &self,
        environment_id: Path<EnvironmentId>,
        agent_id: Path<AgentId>,
        #[oai(name = "expectedFingerprint")] expected_fingerprint: Query<Option<AgentFingerprint>>,
        websocket: WebSocket,
        token: WrappedGolemSecuritySchema,
    ) -> Result<BoxWebSocketUpgraded> {
        let agent_id = OwnedAgentId::new(environment_id.0, &agent_id.0);
        let worker_stream = self
            .connect_to_worker(&agent_id, expected_fingerprint.0, token.0.secret())
            .await?;

        // The stream captured this when it was built, inside the request span.
        let origin = worker_stream.origin();
        let cancel = worker_stream.cancellation();
        let agent_id = agent_id.agent_id;

        let upgraded: BoxWebSocketUpgraded = websocket
            .config(self.connect_websocket.websocket_config())
            .on_upgrade(Box::new(move |socket_stream| {
                Box::pin(async move {
                    let _active = ActiveHttpApiStream::open(HttpApiStreamKind::Connect);
                    let (sink, stream) = socket_stream.split();
                    let _ = proxy_worker_connection(
                        agent_id,
                        origin,
                        cancel,
                        worker_stream,
                        sink,
                        stream,
                        WORKER_CONNECT_PING_INTERVAL,
                        WORKER_CONNECT_PING_TIMEOUT,
                    )
                    .await;
                })
            }));

        Ok(upgraded)
    }

    async fn connect_to_worker(
        &self,
        agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        token: TokenSecret,
    ) -> Result<ConnectWorkerStream> {
        // Noted before the token check, so a token revocation that this service applies during
        // the check refuses the connection.
        let generation = self.worker_service.connection_generation();
        let auth = self.auth_service.authenticate_token(token).await?;
        let record = recorded_http_api_request!("connect_worker", agent_id = agent_id.to_string());

        let response = self
            .worker_service
            .connect(
                agent_id,
                expected_fingerprint,
                auth,
                generation,
                Surface::Rest,
            )
            .instrument(record.span.clone())
            .await
            .map_err(Into::into);

        record.result(response)
    }
}

/// The escaped path `name` of a file read or listing, normalized. Text that no raw path escapes
/// to, and a raw path that is not UTF-8 or has a NUL, give `VALIDATION_ERROR` before the
/// normalization can remove the segment that holds them.
fn make_component_file_path(name: String) -> Result<CanonicalFilePath> {
    if !unescape_file_path(&name)
        .and_then(|raw| String::from_utf8(raw).ok())
        .is_some_and(|raw| !raw.contains('\0'))
    {
        return Err(WorkerServiceError::FileRead(FileReadError::InvalidTarget).into());
    }
    CanonicalFilePath::from_rel_str(&name).map_err(|error| {
        ApiEndpointError::bad_request(
            api::error_code::INVALID_FILE_NAME,
            golem_common::safe(format!("Invalid file name: {error}")),
        )
    })
}

/// The scan allowance of `scanEntries` and `scanMillis`, which go together.
fn scan_allowance(
    scan_entries: Option<u64>,
    scan_millis: Option<u64>,
) -> Result<Option<OplogScanAllowance>> {
    match (scan_entries, scan_millis) {
        (Some(entries), Some(millis)) => Ok(Some(OplogScanAllowance { entries, millis })),
        (None, None) => Ok(None),
        _ => Err(ApiEndpointError::bad_request(
            api::error_code::INVALID_OPLOG_QUERY_PARAMS,
            golem_common::safe(
                "The 'scanEntries' and 'scanMillis' parameters go together".to_string(),
            ),
        )),
    }
}

/// The point of a revision scan from its string form `<index>-<revision>`.
fn parse_revision_scan(value: Option<&str>) -> Result<Option<OplogRevisionScan>> {
    value
        .map(|value| {
            value.parse().map_err(|error: String| {
                ApiEndpointError::bad_request(
                    api::error_code::INVALID_OPLOG_QUERY_PARAMS,
                    golem_common::safe(format!("Invalid 'revisionScan' parameter: {error}")),
                )
            })
        })
        .transpose()
}

/// The range selected by `to`, with optional paired entry and time allowances.
fn oplog_range_read(
    from: Option<u64>,
    query: Option<&str>,
    to: Option<u64>,
    scan_entries: Option<u64>,
    scan_millis: Option<u64>,
) -> Result<Option<OplogRangeRead>> {
    let invalid = |message: &str| {
        ApiEndpointError::bad_request(
            api::error_code::INVALID_OPLOG_QUERY_PARAMS,
            golem_common::safe(message.to_string()),
        )
    };
    let allowance = scan_allowance(scan_entries, scan_millis)?;
    let Some(to) = to else {
        if allowance.is_some() {
            return Err(invalid(
                "The 'scanEntries' and 'scanMillis' parameters need the 'to' parameter",
            ));
        }
        return Ok(None);
    };
    if query.is_some() {
        return Err(invalid(
            "Cannot specify both the 'to' and the 'query' parameters",
        ));
    }
    match from {
        Some(from) if from >= 1 && from <= to => Ok(Some(OplogRangeRead {
            to: OplogIndex::from_u64(to),
            allowance,
        })),
        Some(_) => Err(invalid(
            "The 'from' parameter of a range read must be at least 1 and at most 'to'",
        )),
        None => Err(invalid("The 'to' parameter needs the 'from' parameter")),
    }
}

/// The bytes of an agent file, with where the read found the file.
#[derive(ApiResponse)]
pub enum FileContentResponse {
    #[oai(status = 200)]
    Ok(
        Binary<Body>,
        /// `live` for the live files of the agent, `snapshot` for a filesystem snapshot.
        #[oai(header = "Golem-File-Source")]
        String,
        /// The oplog index of the filesystem snapshot, for a `snapshot` source.
        #[oai(header = "Golem-File-Snapshot-Index")]
        Option<u64>,
    ),
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn a_file_path_refuses_an_invalid_escape_that_normalization_removes() {
        for name in [
            "logs/\\q/../ok",
            "logs/\\x00/../ok",
            "logs/*/../ok",
            "logs/\\x41/../ok",
            "logs/\\xff/../ok",
        ] {
            assert!(
                matches!(
                    make_component_file_path(name.to_string()),
                    Err(ApiEndpointError::BadRequest(Json(ref body)))
                        if body.code == api::error_code::VALIDATION_ERROR
                ),
                "{name}"
            );
        }
        // A valid escaped path keeps its escaped form, and normalization still removes `..`.
        assert_eq!(
            make_component_file_path("logs/a\\*b/../c\\\\d".to_string())
                .unwrap()
                .as_abs_str(),
            "/logs/c\\\\d"
        );
    }
}
