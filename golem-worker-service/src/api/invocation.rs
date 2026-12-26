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

use crate::api::agents::NativeToolResult;
use crate::api::common::ApiEndpointError;
use crate::service::auth::AuthService;
use crate::service::worker::{InvocationListQuery, WorkerService};
use golem_common::base_model::api;
use golem_common::model::caller::{ClaimVisibility, PublicCaller};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{OplogCursor, OplogInclude, OplogIndex, PublicOplogPageEntry};
use golem_common::model::poem::datetime::OpenApiTimestamp;
use golem_common::model::tool::ToolName;
use golem_common::model::{AgentId, IdempotencyKey, OwnedInvocationId};
use golem_common::schema::ExternalTypedSchemaValue;
use golem_service_base::api_tags::ApiTags;
use golem_service_base::model::GetOplogResponse;
use golem_service_base::model::auth::GolemSecurityScheme;
use golem_service_base::model::auth::surface::Surface;
use golem_service_base::poem::SerdeJson;
use golem_service_support::recorded_http_api_request;
use poem_openapi::param::{Header, Path, Query};
use poem_openapi::payload::Json;
use poem_openapi_derive::{ApiResponse, Enum, Object, OpenApi, Union};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::Instrument;

type Result<T> = std::result::Result<T, ApiEndpointError>;

/// The invocations of agents and standalone tools in one environment.
///
/// An invocation ID is `<agent ID>.<UUID>` or `tool:<tool name>.<UUID>`. The ID resolves only in
/// its environment; in any other environment the invocation is not found.
///
/// Until invocation grants exist, `get`, `list` and `lookup` require the agent's `view`
/// permission, and `cancel` its `cancel-invocation` permission.
pub struct InvocationApi {
    worker_service: Arc<WorkerService>,
    auth_service: Arc<dyn AuthService>,
}

#[OpenApi(prefix_path = "/v1/runtime/envs", tag = ApiTags::Invocation)]
impl InvocationApi {
    pub fn new(worker_service: Arc<WorkerService>, auth_service: Arc<dyn AuthService>) -> Self {
        Self {
            worker_service,
            auth_service,
        }
    }

    /// List the invocations of one agent
    ///
    /// Newest change first, with the invocation ID as tie-breaker. Pass `nextCursor` of a page as
    /// `cursor` to get the next one; an invocation that changes while paging appears at most once.
    /// `since` and `until` are inclusive bounds on the last change.
    #[oai(
        path = "/:environment_id/invocations",
        method = "get",
        operation_id = "list_invocations"
    )]
    #[allow(clippy::too_many_arguments)]
    async fn list_invocations(
        &self,
        environment_id: Path<EnvironmentId>,
        /// The agent ID
        agent: Query<AgentId>,
        /// Only invocations of this method name or `tool:<tool>/<command path>`
        operation: Query<Option<String>>,
        /// Only invocations in one of these states
        #[oai(default)]
        state: Query<Vec<InvocationState>>,
        kind: Query<Option<InvocationKind>>,
        since: Query<Option<OpenApiTimestamp>>,
        until: Query<Option<OpenApiTimestamp>>,
        /// At most 1000; the default is 100
        #[oai(name = "pageSize")]
        page_size: Query<Option<u32>>,
        cursor: Query<Option<String>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<InvocationPage>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = agent.0;
        let record = recorded_http_api_request!(
            "list_invocations",
            environment_id = %environment_id.0,
            agent_id = %agent_id,
        );
        let query = InvocationListQuery {
            operation: operation.0,
            states: state.0,
            kind: kind.0,
            since: since.0.map(|value| value.0),
            until: until.0.map(|value| value.0),
            page_size: page_size.0,
            cursor: cursor.0,
        };
        let response = self
            .worker_service
            .list_invocations(environment_id.0, &agent_id, query, auth, Surface::Rest)
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(Into::into);
        record.result(response)
    }

    /// Find the invocations that the caller started with an idempotency key
    ///
    /// The key is matched in the caller's own idempotency scope, against every method and tool
    /// command the agent ran, including those a later revision removed. A removed method is
    /// found only while one of its invocations has the method name outside an external payload;
    /// otherwise pass `operation`. A caller without a scope, and a key used through an HTTP
    /// route, find nothing. No match is `404`.
    /// With `tool`, match each currently deployed command, or only `command` when given.
    /// With both `agent` and `tool`, match hosted tool invocations on that agent.
    #[oai(
        path = "/:environment_id/invocations/lookup",
        method = "get",
        operation_id = "lookup_invocations"
    )]
    async fn lookup_invocations(
        &self,
        environment_id: Path<EnvironmentId>,
        /// The agent ID
        agent: Query<Option<AgentId>>,
        /// The tool name; with an agent, finds invocations hosted on that agent
        tool: Query<Option<ToolName>>,
        /// Only this command path; without it, finds every command of the tool
        command: Query<Option<String>>,
        /// Only the invocation of this method name or `tool:<tool>/<command path>`
        operation: Query<Option<String>>,
        #[oai(name = "Idempotency-Key")] idempotency_key: Header<IdempotencyKey>,
        token: GolemSecurityScheme,
    ) -> Result<Json<InvocationLookupResult>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let agent_id = agent.0;
        let record = recorded_http_api_request!(
            "lookup_invocations",
            environment_id = %environment_id.0,
            agent_id = ?agent_id,
        );
        let response = self
            .worker_service
            .lookup_invocations(
                environment_id.0,
                agent_id.as_ref(),
                &idempotency_key.0,
                operation.0,
                tool.0.as_ref(),
                command.0.as_deref(),
                auth,
                Surface::Rest,
            )
            .instrument(record.span.clone())
            .await
            .map(|invocations| Json(InvocationLookupResult { invocations }))
            .map_err(Into::into);
        record.result(response)
    }

    /// Get an invocation, with its result once it is terminal
    #[oai(
        path = "/:environment_id/invocations/:invocation_id",
        method = "get",
        operation_id = "get_invocation"
    )]
    async fn get_invocation(
        &self,
        environment_id: Path<EnvironmentId>,
        invocation_id: Path<String>,
        /// Include verified claims after authorization to read the invocation's request entry.
        include: Query<Option<OplogInclude>>,
        token: GolemSecurityScheme,
    ) -> Result<Json<Invocation>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let invocation_id = parse_invocation_id(&invocation_id.0)?;
        let record = recorded_http_api_request!(
            "get_invocation",
            environment_id = %environment_id.0,
            invocation_id = %invocation_id,
        );
        let response = self
            .worker_service
            .get_invocation(
                environment_id.0,
                &invocation_id,
                ClaimVisibility::from_include(include.0),
                auth,
                Surface::Rest,
            )
            .instrument(record.span.clone())
            .await
            .map(Json)
            .map_err(Into::into);
        record.result(response)
    }

    /// Interrupt a standalone tool invocation
    ///
    /// Requires an explicit tool interrupt grant. Hosted and ordinary actor invocations use
    /// actor management instead. Interruption preserves the accepted invocation for resume.
    #[oai(
        path = "/:environment_id/invocations/:invocation_id/interrupt",
        method = "post",
        operation_id = "interrupt_tool_invocation"
    )]
    async fn interrupt_tool_invocation(
        &self,
        environment_id: Path<EnvironmentId>,
        invocation_id: Path<String>,
        token: GolemSecurityScheme,
    ) -> Result<()> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let id = parse_invocation_id(&invocation_id.0)?;
        let record = recorded_http_api_request!("interrupt_tool_invocation", environment_id = %environment_id.0, invocation_id = %id);
        let response = self
            .worker_service
            .interrupt_tool_invocation(environment_id.0, &id, auth, Surface::Rest)
            .instrument(record.span.clone())
            .await
            .map_err(Into::into);
        record.result(response)
    }

    /// Resume a standalone tool invocation
    ///
    /// Requires an explicit tool resume grant. Resumes the accepted invocation without
    /// submitting another invocation or changing its identity.
    #[oai(
        path = "/:environment_id/invocations/:invocation_id/resume",
        method = "post",
        operation_id = "resume_tool_invocation"
    )]
    async fn resume_tool_invocation(
        &self,
        environment_id: Path<EnvironmentId>,
        invocation_id: Path<String>,
        token: GolemSecurityScheme,
    ) -> Result<()> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let id = parse_invocation_id(&invocation_id.0)?;
        let record = recorded_http_api_request!("resume_tool_invocation", environment_id = %environment_id.0, invocation_id = %id);
        let response = self
            .worker_service
            .resume_tool_invocation(environment_id.0, &id, auth, Surface::Rest)
            .instrument(record.span.clone())
            .await
            .map_err(Into::into);
        record.result(response)
    }

    /// Read the oplog of a standalone tool invocation
    ///
    /// Requires a tool-owned oplog read grant covering this page. With no start or cursor,
    /// reads from the retained start. Reading the invocation result grants no oplog access.
    #[oai(
        path = "/:environment_id/invocations/:invocation_id/oplog",
        method = "get",
        operation_id = "get_tool_invocation_oplog"
    )]
    #[allow(clippy::too_many_arguments)]
    async fn get_tool_invocation_oplog(
        &self,
        environment_id: Path<EnvironmentId>,
        invocation_id: Path<String>,
        from: Query<Option<u64>>,
        count: Query<u64>,
        cursor: Query<Option<OplogCursor>>,
        include: Query<Option<OplogInclude>>,
        token: GolemSecurityScheme,
    ) -> Result<SerdeJson<GetOplogResponse>> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let id = parse_invocation_id(&invocation_id.0)?;
        let record = recorded_http_api_request!("get_tool_invocation_oplog", environment_id = %environment_id.0, invocation_id = %id);
        let response = async {
            let mut response = self
                .worker_service
                .get_tool_invocation_oplog(
                    environment_id.0,
                    &id,
                    from.0.map(OplogIndex::from_u64),
                    cursor.0,
                    count.0,
                    ClaimVisibility::from_include(include.0),
                    auth,
                    Surface::Rest,
                )
                .await?;
            for entry in &mut response.entries {
                if let PublicOplogPageEntry::Included(entry) = entry {
                    entry.entry.redact_host_managed_values_for_external();
                }
            }
            Ok(SerdeJson(response))
        }
        .instrument(record.span.clone())
        .await;
        record.result(response)
    }

    /// Cancel an invocation
    ///
    /// A `pending` or `scheduled` invocation becomes `cancelled` at once and never runs, and
    /// the answer is `200`. A started invocation records a cancel request, which its code
    /// observes through `invocation-context`; the answer is `202` with `cancelRequested` set,
    /// and the invocation ends when its code returns. A request after the invocation's result
    /// still reaches its background work while it settles: the answer is `202`, and the
    /// recorded result does not change. A terminal invocation whose code no longer runs keeps
    /// its state, and the answer is `200`.
    #[oai(
        path = "/:environment_id/invocations/:invocation_id/cancel",
        method = "post",
        operation_id = "cancel_invocation"
    )]
    async fn cancel_invocation(
        &self,
        environment_id: Path<EnvironmentId>,
        invocation_id: Path<String>,
        token: GolemSecurityScheme,
    ) -> Result<CancelInvocationResponse> {
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let invocation_id = parse_invocation_id(&invocation_id.0)?;
        let record = recorded_http_api_request!(
            "cancel_invocation",
            environment_id = %environment_id.0,
            invocation_id = %invocation_id,
        );
        let response = self
            .worker_service
            .cancel_invocation_by_id(environment_id.0, &invocation_id, auth, Surface::Rest)
            .instrument(record.span.clone())
            .await
            .map(|cancellation| {
                if cancellation.requested {
                    CancelInvocationResponse::Requested(Json(cancellation.summary))
                } else {
                    CancelInvocationResponse::Terminal(Json(cancellation.summary))
                }
            })
            .map_err(Into::into);
        record.result(response)
    }
}

#[derive(ApiResponse, Debug)]
pub enum CancelInvocationResponse {
    /// The invocation is terminal and none of its code runs: it was withdrawn, or it had
    /// already ended.
    #[oai(status = 200)]
    Terminal(Json<InvocationSummary>),
    /// A cancel request is recorded for code of the invocation that still runs: the invocation
    /// itself, or its background work after its result.
    #[oai(status = 202)]
    Requested(Json<InvocationSummary>),
}

/// The summary of an invocation after a cancel, and whether the cancel recorded a request for
/// code of the invocation that still runs.
#[derive(Debug)]
pub struct InvocationCancellation {
    pub summary: InvocationSummary,
    pub requested: bool,
}

fn parse_invocation_id(text: &str) -> Result<OwnedInvocationId> {
    text.parse().map_err(|error: String| {
        ApiEndpointError::bad_request(api::error_code::VALIDATION_ERROR, golem_common::safe(error))
    })
}

/// The lifecycle state of an invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[oai(rename_all = "kebab-case")]
#[serde(rename_all = "kebab-case")]
pub enum InvocationState {
    /// Accepted with a future start time
    Scheduled,
    /// Accepted, not yet started
    Pending,
    /// Executing or ready to execute
    Running,
    /// Blocked on a promise, a timer or a call
    Waiting,
    /// Waiting to retry under the retry policy
    Retrying,
    /// Paused by an operator
    Interrupted,
    /// Ended with its result (terminal)
    Completed,
    /// Ended with its result, after which the agent failed during the invocation's background
    /// work (terminal)
    BackgroundFailed,
    /// Ended by a failure (terminal)
    Failed,
    /// Ended by cancellation (terminal)
    Cancelled,
}

impl InvocationState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::BackgroundFailed | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[oai(rename_all = "kebab-case")]
#[serde(rename_all = "kebab-case")]
pub enum InvocationKind {
    Method,
    Constructor,
    Tool,
}

/// One invocation of an agent. `kind` and `operation` are absent when the invocation's request
/// is not known.
#[derive(Debug, Clone, Serialize, Deserialize, Object)]
#[oai(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub struct InvocationSummary {
    /// `<agent ID>.<UUID>` or `tool:<tool name>.<UUID>`
    pub invocation_id: String,
    pub agent_id: AgentId,
    pub environment_id: EnvironmentId,
    pub state: InvocationState,
    pub kind: Option<InvocationKind>,
    /// The method name, or `tool:<tool>/<command path>`. Absent for the constructor run.
    pub operation: Option<String>,
    pub accepted_at: Option<OpenApiTimestamp>,
    pub changed_at: OpenApiTimestamp,
    /// Whether a recorded cancel request is in effect: from the request until the invocation
    /// and its background work end. A request is a flag, never a state: the invocation keeps
    /// running until its code observes the request and returns.
    pub cancel_requested: bool,
}

/// An invocation with its result. `result` is present once the invocation is `completed`,
/// `background-failed` or `failed`; a completed constructor run has no result.
/// `caller` is absent when the accepted request is unknown. Claims stay hidden unless requested
/// by a reader with oplog read permission for that request entry.
#[derive(Debug, Clone, Serialize, Deserialize, Object)]
#[oai(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub struct Invocation {
    pub summary: InvocationSummary,
    pub result: Option<InvocationOutcome>,
    #[oai(skip_serializing_if_is_none)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<PublicCaller>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Union)]
#[oai(discriminator_name = "type", one_of = true)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum InvocationOutcome {
    Method(InvocationMethodResult),
    Tool(InvocationToolResult),
    Failure(InvocationFailure),
    BackgroundFailure(InvocationBackgroundFailure),
}

#[derive(Debug, Clone, Serialize, Deserialize, Object)]
pub struct InvocationMethodResult {
    pub value: ExternalTypedSchemaValue,
}

#[derive(Debug, Clone, Serialize, Deserialize, Object)]
pub struct InvocationToolResult {
    pub result: NativeToolResult,
}

#[derive(Debug, Clone, Serialize, Deserialize, Object)]
pub struct InvocationFailure {
    pub error: String,
}

/// The recorded result of an invocation, and the failure of the agent during the invocation's
/// background work after it. `value` is absent for the constructor run.
#[derive(Debug, Clone, Serialize, Deserialize, Object)]
pub struct InvocationBackgroundFailure {
    pub value: Option<ExternalTypedSchemaValue>,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Object)]
#[oai(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub struct InvocationPage {
    pub invocations: Vec<InvocationSummary>,
    /// Present when more invocations may follow
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Object)]
pub struct InvocationLookupResult {
    pub invocations: Vec<InvocationSummary>,
}
