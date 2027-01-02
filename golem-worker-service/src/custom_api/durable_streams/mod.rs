// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

mod access;
mod append;
mod encoding;
mod expiry;
mod fork;
mod load;
mod read;
mod session;
mod sse;
mod sse_events;

use super::call_agent::{CallAgentHandler, route_agent_binding, validate_query_parameters};
use super::error::RequestHandlerError;
use super::route_resolver::ResolvedRouteEntry;
use super::{ResponseBody, RichRequest, RouteExecutionResult};
use crate::config::DurableStreamsConfig;
use crate::invocation_session_token::InvocationSessionTokenKeyring;
use crate::service::worker::{AgentBinding, RoutedTarget, WorkerService, WorkerServiceError};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ReadStreamSlotRequest, ReadStreamSlotSuccess,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_session_public::{
    new_durable_stream_session_id, validate_durable_stream_fork_name,
    validate_durable_stream_session_id,
};
use golem_common::model::{AgentId, IdempotencyKey};
use golem_service_base::custom_api::{
    AgentSelection, CallAgentBehaviour, DurableStreamRoutePolicy,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use load::{DurableStreamLoadLimiter, LoadRejection};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub use sse::SseTarget;

const MAX_ITEMS: u32 = 4096;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

fn route_family_id(route: &ResolvedRouteEntry) -> golem_service_base::custom_api::RouteId {
    match &route.route.behavior {
        // A route in another mode is one route, not a family.
        super::RichRouteBehaviour::CallAgent(behaviour) => behaviour
            .durable_streams
            .as_ref()
            .map_or(route.route.route_id, |policy| policy.family_id),
        _ => unreachable!("Durable Streams handler requires an agent route"),
    }
}

fn route_scope(route: &ResolvedRouteEntry) -> String {
    golem_common::model::durable_stream::durable_stream_route_scope(
        &route.route.environment_id.to_string(),
        &route.route.deployment_revision.to_string(),
        &route_family_id(route).to_string(),
    )
}

fn route_stream_load_key(
    environment_id: EnvironmentId,
    deployment_revision: DeploymentRevision,
    route_id: golem_service_base::custom_api::RouteId,
    agent_id: &AgentId,
    session: &str,
    slot: &str,
) -> String {
    format!("{environment_id}:{deployment_revision}:{route_id}:{agent_id}:{session}:{slot}")
}

pub struct DurableStreamsHandler {
    worker_service: Arc<WorkerService>,
    call_agent: Arc<CallAgentHandler>,
    limiter: DurableStreamLoadLimiter,
    long_poll_timeout: Duration,
    max_append_body_bytes: usize,
    forks: crate::config::DurableStreamsForksConfig,
    route_authority: Arc<super::route_authority::RouteAuthority>,
    cursor_keys: Arc<InvocationSessionTokenKeyring>,
}

impl DurableStreamsHandler {
    /// Creates the HTTP handler with shared worker access and node-local load limits.
    pub fn new(
        worker_service: Arc<WorkerService>,
        call_agent: Arc<CallAgentHandler>,
        config: &DurableStreamsConfig,
        route_authority: Arc<super::route_authority::RouteAuthority>,
        cursor_keys: Arc<InvocationSessionTokenKeyring>,
    ) -> Self {
        Self {
            worker_service,
            call_agent,
            limiter: DurableStreamLoadLimiter::new(config.load.clone()),
            long_poll_timeout: config.long_poll_timeout,
            max_append_body_bytes: config.max_append_body_bytes,
            forks: config.forks.clone(),
            route_authority,
            cursor_keys,
        }
    }

    /// Validates the durable-stream route suffix and dispatches session or slot operations.
    pub async fn handle(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let mut suffix = classify_route(
            behaviour.base_path_variables,
            &route.captured_path_parameters,
            &route.route.path,
        );
        if suffix.reserved {
            return Ok(response(StatusCode::NOT_FOUND));
        }
        let policy = behaviour
            .durable_streams
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Durable Streams route has no resolved policy"))?;
        let public_slot = suffix.slot.clone();
        if let Some(public_slot) = public_slot.as_deref() {
            let Some(slot) = policy.slot_by_public_name(public_slot) else {
                return Ok(response(StatusCode::NOT_FOUND));
            };
            suffix.slot = Some(slot.canonical_name.clone());
        }
        if !(suffix.fork.is_some()
            && suffix.slot.is_some()
            && request.underlying.method() == Method::PUT)
            && [
                "stream-forked-from",
                "stream-fork-offset",
                "stream-fork-sub-offset",
            ]
            .iter()
            .any(|name| has_header(request, name))
        {
            return Ok(response(StatusCode::BAD_REQUEST));
        }
        let allow = allowed_methods(&suffix, policy);
        let method_allowed = allow
            .iter()
            .any(|method| request.underlying.method().as_str() == *method);
        let inspect_tombstone = request.underlying.method() == Method::POST
            && suffix
                .slot
                .as_deref()
                .and_then(|slot| policy.slot_by_canonical_name(slot))
                .is_some_and(|slot| !slot.writable());
        if !method_allowed && !inspect_tombstone {
            return Ok(method_not_allowed(&allow));
        }
        let controls: &[&str] =
            if suffix.slot.is_some() && request.underlying.method() == Method::GET {
                &["offset", "cursor", "live"]
            } else {
                &[]
            };
        validate_query_parameters(request, behaviour, controls)?;
        let expiry_policy = if matches!(request.underlying.method(), &Method::PUT | &Method::POST) {
            match expiry::parse_expiry_policy(request) {
                Ok(policy) => policy,
                Err(()) => return Ok(response(StatusCode::BAD_REQUEST)),
            }
        } else if has_header(request, "stream-ttl") || has_header(request, "stream-expires-at") {
            return Ok(response(StatusCode::BAD_REQUEST));
        } else {
            None
        };

        let generated_session =
            request.underlying.method() == Method::PUT && suffix.session.is_none();
        if generated_session {
            suffix.session = Some(new_durable_stream_session_id());
        }
        if suffix
            .session
            .as_deref()
            .is_some_and(|session| validate_durable_stream_session_id(session).is_err())
        {
            // A creating request names a session that cannot exist; any other request names an
            // unknown one.
            let creating = request.underlying.method() == Method::PUT && suffix.fork.is_none();
            return Ok(response(if creating {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::NOT_FOUND
            }));
        }
        if suffix
            .fork
            .as_deref()
            .is_some_and(|fork| validate_durable_stream_fork_name(fork).is_err())
        {
            return Ok(response(StatusCode::NOT_FOUND));
        }
        let scope = route_scope(route);
        let root = self
            .session_target(
                request,
                route,
                behaviour,
                &scope,
                suffix.session.as_deref().unwrap_or_default(),
            )
            .await?;
        let target = match suffix.fork.as_deref() {
            Some(fork) => RoutedTarget::existing(
                AgentId::durable_stream_fork(route.route.environment_id, root.agent_id, fork),
                root.agent_type.clone(),
            ),
            None => root.clone(),
        };
        let agent_id = target.agent_id;
        match (request.underlying.method(), suffix.session, suffix.slot) {
            (&Method::PUT, Some(session), Some(slot)) if suffix.fork.is_some() => {
                self.fork(
                    request,
                    route,
                    behaviour,
                    &root.agent_id,
                    &agent_id,
                    suffix.fork.as_deref().unwrap(),
                    &session,
                    &slot,
                    public_slot.as_deref().unwrap(),
                    policy.allow_external_writes,
                    expiry_policy,
                )
                .await
            }
            (&Method::POST, Some(session), Some(slot)) => {
                self.append(
                    request,
                    route,
                    behaviour,
                    &target,
                    &session,
                    &slot,
                    suffix.fork.is_none(),
                    &allow.join(", "),
                    expiry_policy,
                )
                .await
            }
            (&Method::POST, _, _) => unreachable!("POST resource policy checked before dispatch"),
            (&Method::DELETE, Some(session), slot) => {
                self.delete(request, route, behaviour, &agent_id, session, slot)
                    .await
            }
            (&Method::PUT, Some(session), None) if generated_session => {
                self.create_generated(request, route, behaviour, &target, &session, expiry_policy)
                    .await
            }
            (&Method::PUT, Some(session), slot) => {
                if suffix.fork.is_some() {
                    unreachable!("fork session PUT rejected by resource policy");
                }
                self.put(
                    request,
                    route,
                    behaviour,
                    &target,
                    &session,
                    slot.as_deref(),
                    expiry_policy,
                )
                .await
            }
            (&Method::HEAD, Some(session), Some(slot))
            | (&Method::GET, Some(session), Some(slot)) => {
                self.read(request, route, behaviour, &agent_id, session, slot)
                    .await
            }
            (&Method::HEAD, Some(session), None) | (&Method::GET, Some(session), None) => {
                self.describe(request, route, behaviour, &agent_id, &session)
                    .await
            }
            _ => unreachable!("method and resource policy checked before dispatch"),
        }
    }

    /// The agent that the route selects for the invocation of `session` in `scope`.
    async fn session_target(
        &self,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        scope: &str,
        session: &str,
    ) -> Result<RoutedTarget, RequestHandlerError> {
        let binding = route_agent_binding(request, route, &behaviour.agent_selection, |_| {
            AgentBinding::StreamSession {
                route_scope: scope.to_owned(),
                session: session.to_owned(),
            }
        })?;
        let constructor = if matches!(binding, AgentBinding::Id(_)) {
            None
        } else {
            Some(CallAgentHandler::route_constructor(
                route,
                &behaviour.agent_type,
                &behaviour.constructor_input,
                &behaviour.constructor_parameters,
            )?)
        };
        let request_key = golem_common::model::invocation_id::InvocationRequestKey::RouteSession {
            scope: scope.to_owned(),
            key: IdempotencyKey::new(session.to_owned()),
        };
        let (target, _, _) = self
            .worker_service
            .bound_invocation_target(
                behaviour.component_id,
                &behaviour.agent_type,
                constructor.as_ref(),
                binding,
                &request_key,
                &behaviour.method_name,
                &AuthCtx::System,
                Surface::HttpRoute,
            )
            .await?;
        Ok(target)
    }

    /// Reads one slot of a session. The empty slot name addresses the session
    /// itself and returns its slot list. `None` means the agent does not exist.
    async fn read_slot(
        &self,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        session: &str,
        slot: &str,
        from_offset: Vec<u8>,
        max_items: u32,
        wait_millis: u64,
    ) -> Result<Option<ReadStreamSlotSuccess>, RequestHandlerError> {
        self.read_slot_admitted(
            route,
            agent_id,
            session,
            slot,
            from_offset,
            max_items,
            wait_millis,
            golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotReadAdmission::Head,
            None,
        )
        .await
    }

    async fn read_slot_admitted(
        &self,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        session: &str,
        slot: &str,
        from_offset: Vec<u8>,
        max_items: u32,
        wait_millis: u64,
        admission: golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotReadAdmission,
        invocation_key: Option<golem_schema::proto::golem::common::Uuid>,
    ) -> Result<Option<ReadStreamSlotSuccess>, RequestHandlerError> {
        self.read_slot_request(
            agent_id,
            ReadStreamSlotRequest {
                agent_id: Some((*agent_id).into()),
                environment_id: Some(route.route.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                route_scope: route_scope(route),
                session: session.into(),
                slot: slot.into(),
                from_offset,
                max_items,
                max_bytes: MAX_BYTES,
                wait_millis,
                expected_method: route_method(route).to_owned(),
                admission: admission as i32,
                invocation_key,
                await_outcome: false,
            },
        )
        .await
    }

    async fn read_slot_request(
        &self,
        agent_id: &AgentId,
        request: ReadStreamSlotRequest,
    ) -> Result<Option<ReadStreamSlotSuccess>, RequestHandlerError> {
        match self
            .worker_service
            .read_stream_slot(agent_id, request)
            .await
        {
            Err(WorkerServiceError::AgentNotFound(_))
            | Err(WorkerServiceError::GolemError(WorkerExecutorError::AgentNotFound { .. })) => {
                Ok(None)
            }
            other => other.map_err(Into::into),
        }
    }
}

pub(super) fn error_response(
    error: RequestHandlerError,
) -> Result<RouteExecutionResult, RequestHandlerError> {
    use crate::service::worker::CallWorkerExecutorError;
    if let RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
        WorkerExecutorError::PendingBoundFull {
            retry_after_seconds,
            ..
        },
    )) = &error
    {
        let mut result = response(StatusCode::TOO_MANY_REQUESTS);
        result
            .headers
            .insert(http::header::RETRY_AFTER, (*retry_after_seconds).into());
        return Ok(result);
    }
    let status = match &error {
        RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
            WorkerExecutorError::InvalidRequest { details },
        )) if details.starts_with("IdempotencyConflict:") => {
            return Ok(idempotency_key_problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "idempotency-key-conflict",
            ));
        }
        // Only a creating request gets this answer, so no other request learns that the session
        // existed.
        RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
            WorkerExecutorError::InvalidRequest { details },
        )) if details.starts_with("IdempotencyKeyExpired:") => {
            return Ok(idempotency_key_problem(
                StatusCode::CONFLICT,
                "idempotency-key-expired",
            ));
        }
        RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
            WorkerExecutorError::InvalidRequest { details },
        )) if details.starts_with("NotFound:") => StatusCode::NOT_FOUND,
        RequestHandlerError::AgentInvocationFailed(WorkerServiceError::AgentNotFound(_))
        | RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
            WorkerExecutorError::AgentNotFound { .. }
            | WorkerExecutorError::ComponentNotFound { .. },
        )) => StatusCode::NOT_FOUND,
        RequestHandlerError::AgentInvocationFailed(WorkerServiceError::InternalCallError(
            CallWorkerExecutorError::FailedToGetRoutingTable(_)
            | CallWorkerExecutorError::FailedToConnectToPod(_),
        ))
        | RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
            WorkerExecutorError::InvalidShardId { .. } | WorkerExecutorError::ShardingNotReady,
        )) => StatusCode::SERVICE_UNAVAILABLE,
        RequestHandlerError::AgentInvocationFailed(WorkerServiceError::TypeChecker(_))
        | RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
            WorkerExecutorError::InvalidRequest { .. }
            | WorkerExecutorError::ParamTypeMismatch { .. }
            | WorkerExecutorError::ValueMismatch { .. },
        ))
        | RequestHandlerError::BodyIsNotValidJson { .. }
        | RequestHandlerError::JsonBodyParsingFailed { .. }
        | RequestHandlerError::ValueParsingFailed { .. }
        | RequestHandlerError::ParameterParsingFailed { .. }
        | RequestHandlerError::InvalidParameter { .. }
        | RequestHandlerError::UnknownQueryParameter { .. }
        | RequestHandlerError::MissingValue { .. }
        | RequestHandlerError::TooManyValues { .. }
        | RequestHandlerError::HeaderIsNotAscii { .. } => StatusCode::BAD_REQUEST,
        _ => return Err(error),
    };
    let mut result = response(status);
    if status == StatusCode::SERVICE_UNAVAILABLE {
        result
            .headers
            .insert(http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    Ok(result)
}

fn route_method(route: &ResolvedRouteEntry) -> &str {
    match &route.route.behavior {
        super::RichRouteBehaviour::CallAgent(behaviour) => &behaviour.method_name,
        _ => unreachable!("Durable Streams handler requires an agent route"),
    }
}

fn allowed_methods(suffix: &Suffix, policy: &DurableStreamRoutePolicy) -> Vec<&'static str> {
    let Some(canonical_slot) = suffix.slot.as_deref() else {
        return if suffix.fork.is_some() {
            vec!["HEAD", "GET"]
        } else if suffix.session.is_some() {
            let mut methods = vec!["PUT", "HEAD", "GET"];
            if policy.allow_invocation_delete {
                methods.push("DELETE");
            }
            methods
        } else {
            vec!["PUT"]
        };
    };

    let mut methods = vec!["PUT", "HEAD", "GET"];
    if policy.allow_stream_delete {
        methods.push("DELETE");
    }
    if policy.allow_external_writes
        && policy
            .slot_by_canonical_name(canonical_slot)
            .is_some_and(|slot| slot.writable())
    {
        methods.push("POST");
    }
    methods
}

fn method_not_allowed(allow: &[&str]) -> RouteExecutionResult {
    let mut result = response(StatusCode::METHOD_NOT_ALLOWED);
    result.headers.insert(
        http::header::ALLOW,
        allow.join(", ").parse().expect("HTTP methods are valid"),
    );
    result
}

/// Path captures after the route's own variables: `.../{session}/streams/{slot}`.
struct Suffix {
    fork: Option<String>,
    session: Option<String>,
    slot: Option<String>,
    reserved: bool,
}

fn classify_route(
    base_vars: u32,
    variables: &[String],
    path: &[golem_service_base::custom_api::PathSegment],
) -> Suffix {
    let base_vars = base_vars as usize;
    use golem_service_base::custom_api::PathSegment::{Literal, Variable};
    let has_slot_suffix = path.ends_with(&[
        Literal {
            value: "streams".into(),
        },
        Variable {
            display_name: "slot".into(),
        },
    ]);
    let suffix = if has_slot_suffix {
        &path[..path.len() - 2]
    } else {
        path
    };
    let is_fork = suffix.ends_with(&[
        Literal {
            value: "forks".into(),
        },
        Variable {
            display_name: "fork".into(),
        },
        Literal {
            value: "invocations".into(),
        },
        Variable {
            display_name: "session".into(),
        },
    ]) && variables.len() == base_vars + 2 + usize::from(has_slot_suffix);
    let fork = is_fork.then(|| variables.get(base_vars).cloned()).flatten();
    let extra = usize::from(is_fork);
    let session = variables.get(base_vars + extra).cloned();
    let slot = variables.get(base_vars + extra + 1).cloned();
    Suffix {
        fork,
        reserved: slot.as_deref().is_some_and(|s| s.starts_with("__ds")),
        session,
        slot,
    }
}

#[cfg(test)]
fn classify(base_vars: u32, variables: &[String]) -> Suffix {
    classify_route(base_vars, variables, &[])
}

fn has_header(r: &RichRequest, n: &str) -> bool {
    r.headers().contains_key(n)
}

fn canonical_selector_path(
    path: &str,
    route: &ResolvedRouteEntry,
    behaviour: &CallAgentBehaviour,
) -> Result<String, RequestHandlerError> {
    let AgentSelection::Path { index } = behaviour.agent_selection else {
        return Ok(path.to_owned());
    };
    let segment_index = route
        .route
        .path
        .iter()
        .enumerate()
        .filter(|(_, segment)| {
            matches!(
                segment,
                golem_service_base::custom_api::PathSegment::Variable { .. }
                    | golem_service_base::custom_api::PathSegment::CatchAll { .. }
            )
        })
        .nth(usize::from(index))
        .expect("Compiled agent ID capture is missing")
        .0
        + 1;
    let mut segments: Vec<_> = path.split('/').map(str::to_owned).collect();
    let segment = segments
        .get_mut(segment_index)
        .ok_or(RequestHandlerError::MissingValue {
            expected: "agent ID path selector",
        })?;
    let decoded =
        urlencoding::decode(segment).map_err(|_| RequestHandlerError::ValueParsingFailed {
            value: segment.clone(),
            expected: "UUID",
        })?;
    let uuid = Uuid::parse_str(&decoded).map_err(|_| RequestHandlerError::ValueParsingFailed {
        value: segment.clone(),
        expected: "UUID",
    })?;
    *segment = uuid.to_string();
    Ok(segments.join("/"))
}

fn resource_url(
    request: &RichRequest,
    route: &ResolvedRouteEntry,
    behaviour: &CallAgentBehaviour,
    path: &str,
) -> Result<String, RequestHandlerError> {
    let mut url = canonical_selector_path(path, route, behaviour)?;
    if let AgentSelection::Query { name } = &behaviour.agent_selection
        && let AgentBinding::Id(agent_id) =
            route_agent_binding(request, route, &behaviour.agent_selection, |_| {
                AgentBinding::Constructor
            })?
    {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(name, &agent_id.to_string())
            .finish();
        url.push('?');
        url.push_str(&query);
    }
    Ok(url)
}

pub(crate) fn response(status: StatusCode) -> RouteExecutionResult {
    let headers = HeaderMap::from_iter([(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    )]);
    RouteExecutionResult {
        status,
        headers,
        body: ResponseBody::NoBody,
    }
}

/// A creating request whose session ID cannot start its invocation.
fn idempotency_key_problem(status: StatusCode, error: &str) -> RouteExecutionResult {
    body_response(
        status,
        serde_json::json!({
            "type": "about:blank",
            "status": status.as_u16(),
            "error": error,
        })
        .to_string()
        .into_bytes(),
        "application/problem+json",
    )
}

fn body_response(status: StatusCode, body: Vec<u8>, ct: &'static str) -> RouteExecutionResult {
    let mut result = response(status);
    result.body = ResponseBody::PoemBody {
        body: poem::Body::from_bytes(body.into()),
        content_type: Some(ct),
    };
    result
}

fn rejection_response(rejection: LoadRejection) -> RouteExecutionResult {
    let mut result = response(rejection.status_code());
    result
        .headers
        .insert(http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::agent::AgentMode;
    use golem_service_base::custom_api::{
        DurableStreamRepresentation, DurableStreamSlot, DurableStreamSlotDirection,
    };
    use test_r::test;

    #[test]
    async fn creation_replay_and_existing_slot_put_retain_invocation_receipts() {
        use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            CreateStreamSessionSuccess, ReadStreamSlotSuccess,
        };
        use golem_common::model::OwnedInvocationId;
        use golem_service_base::custom_api::{
            MethodParameter, PathSegmentType, QueryOrHeaderType, RouteBehaviour,
        };

        let harness = crate::mcp::InvocationHarness::with_run_method(AgentMode::Durable);
        let handler = DurableStreamsHandler::new(
            harness.worker_service.clone(),
            Arc::new(CallAgentHandler::new(harness.worker_service.clone())),
            &DurableStreamsConfig::default(),
            crate::custom_api::route_authority::test_route_authority(),
            crate::invocation_session_token::test_keyring(),
        );
        let mut compiled = test_route(1, "/run", Some("PUT"), "typed");
        let RouteBehaviour::CallAgent(call) = &mut compiled.behavior else {
            unreachable!()
        };
        let slot = DurableStreamSlot {
            canonical_name: "events".into(),
            public_name: "events".into(),
            direction: DurableStreamSlotDirection::Input,
            content_type: "application/json".into(),
            representation: DurableStreamRepresentation::Json,
        };
        call.durable_streams = Some(DurableStreamRoutePolicy {
            family_id: 1,
            slots: vec![slot],
            allow_external_writes: true,
            allow_stream_delete: true,
            allow_invocation_delete: true,
            load: None,
        });
        let resolver = test_resolver(vec![compiled]);
        let request = || {
            RichRequest::new(
                poem::Request::builder()
                    .method(Method::PUT)
                    .uri("/run".parse().unwrap())
                    .header("host", "example.com")
                    .finish(),
            )
        };
        let route = resolver
            .resolve_matching_route(&request().underlying)
            .await
            .unwrap();
        let super::super::RichRouteBehaviour::CallAgent(call) = &route.route.behavior else {
            unreachable!()
        };
        let mut call = call.clone();
        let owner = AgentId::random(harness.type_id);
        let target = RoutedTarget::existing(owner, None);
        let key = Uuid::new_v4();
        let expected = OwnedInvocationId::new(owner, key.into());
        for replayed in [false, true] {
            harness.durable_stream_creations.lock().unwrap().push_back(
                CreateStreamSessionSuccess {
                    invocation_key: Some(key.into()),
                    replayed,
                    session: "session".into(),
                    ..Default::default()
                },
            );
            let mut request = request();
            let (created, _) = handler
                .create(&mut request, &route, &call, &target, "session", None)
                .await
                .unwrap()
                .unwrap_or_else(|denied| panic!("the start was denied: {}", denied.status));
            assert_eq!(created.replayed, replayed);
            let receipt = request.accepted_invocation.unwrap();
            assert_eq!(receipt.id, expected);
            assert_eq!(receipt.environment_id, route.route.environment_id);
        }
        for replayed in [false, true] {
            for accepted in [false, true] {
                harness.durable_stream_reads.lock().unwrap().push_back(Some(
                    ReadStreamSlotSuccess {
                        invocation_key: Some(key.into()),
                        agent_fingerprint: Some(Uuid::from_u128(1).into()),
                        content_type: "application/json".into(),
                        writable: true,
                        ..Default::default()
                    },
                ));
                if accepted {
                    harness.durable_stream_creations.lock().unwrap().push_back(
                        CreateStreamSessionSuccess {
                            invocation_key: Some(key.into()),
                            replayed,
                            session: "session".into(),
                            ..Default::default()
                        },
                    );
                }
                let mut request = request();
                assert!(
                    handler
                        .put(
                            &mut request,
                            &route,
                            &call,
                            &target,
                            "session",
                            Some("events"),
                            None,
                        )
                        .await
                        .is_err()
                );
                assert_eq!(
                    request
                        .accepted_invocation
                        .as_ref()
                        .map(|receipt| &receipt.id),
                    accepted.then_some(&expected)
                );
                assert!(harness.durable_stream_reads.lock().unwrap().is_empty());
                assert!(harness.durable_stream_creations.lock().unwrap().is_empty());
            }
        }
        call.method_parameters.push(MethodParameter::Header {
            header_name: "argument".into(),
            parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::Str),
        });
        for rejected in [false, true] {
            harness
                .durable_stream_reads
                .lock()
                .unwrap()
                .push_back(Some(ReadStreamSlotSuccess {
                    invocation_key: Some(key.into()),
                    agent_fingerprint: Some(Uuid::from_u128(1).into()),
                    content_type: "application/json".into(),
                    writable: true,
                    tombstoned: rejected,
                    ..Default::default()
                }));
            let mut request = request();
            let result = handler
                .put(
                    &mut request,
                    &route,
                    &call,
                    &target,
                    "session",
                    Some("events"),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                result.status,
                if rejected {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::OK
                }
            );
            assert_eq!(
                request
                    .accepted_invocation
                    .as_ref()
                    .map(|receipt| &receipt.id),
                (!rejected).then_some(&expected)
            );
        }
        assert!(harness.durable_stream_creations.lock().unwrap().is_empty());
    }

    #[test]
    async fn the_manifest_shows_each_slot_terminal_and_the_outcome_once_ended() {
        use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
        use crate::service::worker::WorkerServiceError;
        use golem_api_grpc::proto::golem::worker::StreamTerminal as ProtoTerminal;
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            ReadStreamSlotSuccess, StreamSlotInvocationOutcome, stream_slot_invocation_outcome,
        };
        use golem_common::SafeDisplay;
        use golem_common::model::durable_stream::{StreamError, StreamTerminal};
        use golem_service_base::custom_api::RouteBehaviour;
        use golem_service_base::error::worker_executor::WorkerExecutorError;

        let harness = crate::mcp::InvocationHarness::with_run_method(AgentMode::Durable);
        let handler = DurableStreamsHandler::new(
            harness.worker_service.clone(),
            Arc::new(CallAgentHandler::new(harness.worker_service.clone())),
            &DurableStreamsConfig::default(),
            crate::custom_api::route_authority::test_route_authority(),
            crate::invocation_session_token::test_keyring(),
        );
        let mut compiled = test_route(1, "/run/invocations/{session}", Some("GET"), "typed");
        let RouteBehaviour::CallAgent(call) = &mut compiled.behavior else {
            unreachable!()
        };
        let slot = |canonical: &str, public: &str, direction| DurableStreamSlot {
            canonical_name: canonical.into(),
            public_name: public.into(),
            direction,
            content_type: "application/json".into(),
            representation: DurableStreamRepresentation::Json,
        };
        call.durable_streams = Some(DurableStreamRoutePolicy {
            family_id: 1,
            slots: vec![
                slot("$result", "responses", DurableStreamSlotDirection::Output),
                slot("events", "events", DurableStreamSlotDirection::Input),
                slot("summary", "summary", DurableStreamSlotDirection::Output),
            ],
            allow_external_writes: true,
            allow_stream_delete: true,
            allow_invocation_delete: true,
            load: None,
        });
        let resolver = test_resolver(vec![compiled]);
        let request = || {
            RichRequest::new(
                poem::Request::builder()
                    .method(Method::GET)
                    .uri("/run/invocations/session".parse().unwrap())
                    .header("host", "example.com")
                    .finish(),
            )
        };
        let route = resolver
            .resolve_matching_route(&request().underlying)
            .await
            .unwrap();
        let super::super::RichRouteBehaviour::CallAgent(call) = &route.route.behavior else {
            unreachable!()
        };
        let agent_id = AgentId::random(harness.type_id);
        let terminal = |terminal: StreamTerminal| Some(ProtoTerminal::try_from(terminal).unwrap());
        let failed = |error: WorkerExecutorError| {
            Some(StreamSlotInvocationOutcome {
                outcome: Some(stream_slot_invocation_outcome::Outcome::Failed(
                    error.into(),
                )),
            })
        };
        let completed = Some(StreamSlotInvocationOutcome {
            outcome: Some(stream_slot_invocation_outcome::Outcome::Completed(
                Default::default(),
            )),
        });
        let manifest =
            |outcome: Option<StreamSlotInvocationOutcome>,
             slots: Vec<(&str, bool, bool, Option<ProtoTerminal>)>| {
                let names = slots.iter().map(|(name, ..)| name.to_string()).collect();
                let mut reads = harness.durable_stream_reads.lock().unwrap();
                let session = ReadStreamSlotSuccess {
                    slots: names,
                    outcome: outcome.clone(),
                    invocation_key: Some(Uuid::from_u128(1).into()),
                    agent_fingerprint: Some(Uuid::from_u128(2).into()),
                    ..Default::default()
                };
                // The resolve before the decision, then the touching read.
                reads.push_back(Some(session.clone()));
                reads.push_back(Some(session));
                for (_, closed, tombstoned, terminal) in slots {
                    reads.push_back(Some(ReadStreamSlotSuccess {
                        closed,
                        tombstoned,
                        terminal,
                        outcome: outcome.clone(),
                        ..Default::default()
                    }));
                }
            };
        let describe = || async {
            let response = handler
                .describe(&request(), &route, call, &agent_id, "session")
                .await
                .unwrap();
            assert_eq!(response.status, StatusCode::OK);
            let ResponseBody::PoemBody { body, .. } = response.body else {
                panic!("manifest has no body")
            };
            serde_json::from_slice::<serde_json::Value>(&body.into_bytes().await.unwrap()).unwrap()
        };

        manifest(
            completed,
            vec![
                (
                    "$result",
                    true,
                    false,
                    terminal(StreamTerminal::Failed(StreamError::Trapped("boom".into()))),
                ),
                (
                    "events",
                    false,
                    true,
                    terminal(StreamTerminal::Failed(StreamError::Interrupted(
                        "deleted".into(),
                    ))),
                ),
                ("summary", true, false, None),
            ],
        );
        let body = describe().await;
        assert_eq!(body["closed"], true);
        assert_eq!(body["outcome"], serde_json::json!({"kind": "completed"}));
        assert_eq!(body["streams"][0]["name"], "responses");
        assert_eq!(
            body["streams"][0]["terminal"],
            serde_json::json!({"kind": "failed", "error": {"kind": "trapped", "message": "boom"}})
        );
        assert_eq!(
            body["streams"][1]["terminal"],
            serde_json::json!({"kind": "failed", "error": {"kind": "interrupted", "message": "deleted"}})
        );
        assert!(body["streams"][2].get("terminal").is_none());

        manifest(
            None,
            vec![
                (
                    "$result",
                    false,
                    false,
                    terminal(StreamTerminal::Failed(StreamError::Trapped("late".into()))),
                ),
                (
                    "events",
                    true,
                    false,
                    terminal(StreamTerminal::ConsumerCancelled { details: None }),
                ),
            ],
        );
        let body = describe().await;
        assert_eq!(body["closed"], false);
        assert!(body.get("outcome").is_none());
        assert!(body["streams"][0].get("terminal").is_none());
        assert_eq!(
            body["streams"][1]["terminal"],
            serde_json::json!({"kind": "consumer-cancelled", "details": null})
        );

        for error in [
            WorkerExecutorError::InvalidRequest {
                details: "bad input".into(),
            },
            WorkerExecutorError::InvocationCancelled,
        ] {
            let expected = WorkerServiceError::GolemError(error.clone()).to_safe_string();
            manifest(failed(error), vec![("$result", true, false, None)]);
            let body = describe().await;
            assert_eq!(
                body["outcome"],
                serde_json::json!({"kind": "failed", "error": expected})
            );
            assert!(body["streams"][0].get("terminal").is_none());
        }

        // A queued session has no slots: it is open while it waits, and closed once its
        // cancellation was requested or its invocation ended without starting.
        for (closed, outcome) in [
            (false, None),
            (true, None),
            (true, failed(WorkerExecutorError::InvocationCancelled)),
        ] {
            let session = ReadStreamSlotSuccess {
                queued: true,
                closed,
                outcome,
                invocation_key: Some(Uuid::from_u128(1).into()),
                agent_fingerprint: Some(Uuid::from_u128(2).into()),
                ..Default::default()
            };
            harness
                .durable_stream_reads
                .lock()
                .unwrap()
                .extend([Some(session.clone()), Some(session)]);
            let body = describe().await;
            assert_eq!(body["closed"], closed, "{body}");
            assert_eq!(body["streams"], serde_json::json!([]));
        }
        assert!(harness.durable_stream_reads.lock().unwrap().is_empty());
    }

    #[test]
    async fn query_keys_are_checked_before_session_and_resource_side_effects() {
        use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
        use golem_service_base::custom_api::{
            AgentRouteMode, MethodParameter, PathSegmentType, QueryOrHeaderType, RouteBehaviour,
        };
        let harness = crate::mcp::InvocationHarness::with_run_method(AgentMode::Durable);
        let handler = DurableStreamsHandler::new(
            harness.worker_service.clone(),
            Arc::new(CallAgentHandler::new(harness.worker_service.clone())),
            &DurableStreamsConfig::default(),
            crate::custom_api::route_authority::test_route_authority(),
            crate::invocation_session_token::test_keyring(),
        );
        for (method, path) in [
            ("PUT", "/run"),
            ("PUT", "/run/invocations/session"),
            ("GET", "/run/invocations/session"),
            ("DELETE", "/run/invocations/session"),
            ("GET", "/run/invocations/session/streams/events"),
            ("HEAD", "/run/invocations/session/streams/events"),
            ("POST", "/run/invocations/session/streams/events"),
            ("PUT", "/run/invocations/session/streams/events"),
            ("DELETE", "/run/invocations/session/streams/events"),
        ] {
            let pattern = path
                .replace("/session", "/{session}")
                .replace("/events", "/{slot}");
            let mut route = test_route(1, &pattern, Some(method), "typed");
            let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
                unreachable!()
            };
            call.route_mode = AgentRouteMode::DurableStreams;
            call.durable_streams = Some(DurableStreamRoutePolicy {
                family_id: 1,
                slots: vec![DurableStreamSlot {
                    canonical_name: "events".into(),
                    public_name: "events".into(),
                    direction: DurableStreamSlotDirection::Input,
                    content_type: "application/json".into(),
                    representation: DurableStreamRepresentation::Json,
                }],
                allow_external_writes: true,
                allow_stream_delete: true,
                allow_invocation_delete: true,
                load: None,
            });
            call.method_parameters = vec![MethodParameter::Query {
                query_parameter_name: "required".into(),
                parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::U32),
            }];
            let resolver = test_resolver(vec![route]);
            let request = poem::Request::builder()
                .method(method.parse().unwrap())
                .uri(
                    format!(
                        "{}?unknown=x",
                        path.replace("/session", "/0f8fad5b-d9cb-469f-a165-70867728950e")
                    )
                    .parse()
                    .unwrap(),
                )
                .header("host", "example.com")
                .body(poem::Body::from_bytes_stream(futures::stream::poll_fn(
                    |_| -> std::task::Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
                        panic!("must not read body")
                    },
                )));
            let route = resolver.resolve_matching_route(&request).await.unwrap();
            let super::super::RichRouteBehaviour::CallAgent(call) = &route.route.behavior else {
                unreachable!()
            };
            let error = handler
                .handle(&mut RichRequest::new(request), &route, call)
                .await
                .unwrap_err();
            assert!(
                matches!(error, RequestHandlerError::UnknownQueryParameter { ref name } if name == "unknown"),
                "{method} {path}: {error}"
            );
        }
        assert!(harness.metadata_reads.lock().unwrap().is_empty());
    }

    #[test]
    async fn a_malformed_session_id_is_refused_before_any_effect() {
        use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
        use golem_service_base::custom_api::{AgentRouteMode, RouteBehaviour};
        let harness = crate::mcp::InvocationHarness::with_run_method(AgentMode::Durable);
        let handler = DurableStreamsHandler::new(
            harness.worker_service.clone(),
            Arc::new(CallAgentHandler::new(harness.worker_service.clone())),
            &DurableStreamsConfig::default(),
            crate::custom_api::route_authority::test_route_authority(),
            crate::invocation_session_token::test_keyring(),
        );
        let valid = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let uppercase = valid.to_uppercase();
        let braced = format!("{{{valid}}}");
        let unhyphenated = valid.replace('-', "");
        let sessions = [uppercase.as_str(), &braced, &unhyphenated, "report-42"];
        let endpoints = [
            ("PUT", "/run/invocations/{session}", StatusCode::BAD_REQUEST),
            (
                "PUT",
                "/run/invocations/{session}/streams/events",
                StatusCode::BAD_REQUEST,
            ),
            ("HEAD", "/run/invocations/{session}", StatusCode::NOT_FOUND),
            ("GET", "/run/invocations/{session}", StatusCode::NOT_FOUND),
            (
                "DELETE",
                "/run/invocations/{session}",
                StatusCode::NOT_FOUND,
            ),
            (
                "GET",
                "/run/invocations/{session}/streams/events",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/run/invocations/{session}/streams/events",
                StatusCode::NOT_FOUND,
            ),
            (
                "PUT",
                "/run/forks/fork/invocations/{session}/streams/events",
                StatusCode::NOT_FOUND,
            ),
        ];
        let routes = endpoints
            .iter()
            .enumerate()
            .map(|(index, (method, pattern, _))| {
                let pattern = pattern
                    .replace("/fork/", "/{fork}/")
                    .replace("/events", "/{slot}");
                let mut route = test_route(index as i32 + 1, &pattern, Some(method), "typed");
                let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
                    unreachable!()
                };
                call.route_mode = AgentRouteMode::DurableStreams;
                call.durable_streams = Some(DurableStreamRoutePolicy {
                    family_id: 1,
                    slots: vec![DurableStreamSlot {
                        canonical_name: "events".into(),
                        public_name: "events".into(),
                        direction: DurableStreamSlotDirection::Input,
                        content_type: "application/json".into(),
                        representation: DurableStreamRepresentation::Json,
                    }],
                    allow_external_writes: true,
                    allow_stream_delete: true,
                    allow_invocation_delete: true,
                    load: None,
                });
                route
            })
            .collect();
        let resolver = test_resolver(routes);
        for session in sessions {
            for (method, pattern, expected) in &endpoints {
                let path = pattern.replace(
                    "{session}",
                    &session.replace('{', "%7B").replace('}', "%7D"),
                );
                let request = poem::Request::builder()
                    .method(method.parse().unwrap())
                    .uri(path.parse().unwrap())
                    .header("host", "example.com")
                    .finish();
                let route = resolver.resolve_matching_route(&request).await.unwrap();
                let super::super::RichRouteBehaviour::CallAgent(call) = &route.route.behavior
                else {
                    unreachable!()
                };
                let response = handler
                    .handle(&mut RichRequest::new(request), &route, call)
                    .await
                    .unwrap();
                assert_eq!(response.status, *expected, "{method} {path}");
            }
        }
        assert!(harness.metadata_reads.lock().unwrap().is_empty());
    }

    #[test]
    async fn sessions_use_the_family_scope_and_forks_ignore_the_route() {
        use crate::custom_api::model::RichCompiledRoute;
        use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
        use golem_common::model::invocation_id::InvocationRequestKey;
        use golem_service_base::custom_api::{AgentRouteMode, RouteBehaviour};

        let endpoints = [
            ("PUT", "/run"),
            ("PUT", "/run/invocations/session"),
            ("HEAD", "/run/invocations/session"),
            ("GET", "/run/invocations/session"),
            ("DELETE", "/run/invocations/session"),
            ("PUT", "/run/invocations/session/streams/input"),
            ("HEAD", "/run/invocations/session/streams/input"),
            ("GET", "/run/invocations/session/streams/input"),
            ("DELETE", "/run/invocations/session/streams/input"),
            ("POST", "/run/invocations/session/streams/input"),
            ("HEAD", "/run/forks/fork/invocations/session"),
            ("GET", "/run/forks/fork/invocations/session"),
            ("HEAD", "/run/forks/fork/invocations/session/streams/input"),
            ("GET", "/run/forks/fork/invocations/session/streams/input"),
            ("PUT", "/run/forks/fork/invocations/session/streams/input"),
            ("POST", "/run/forks/fork/invocations/session/streams/input"),
            (
                "DELETE",
                "/run/forks/fork/invocations/session/streams/input",
            ),
        ];
        let routes = endpoints
            .iter()
            .enumerate()
            .map(|(index, (method, path))| {
                let mut route = test_route(37 + index as i32, path, Some(method), "typed");
                let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
                    unreachable!()
                };
                call.route_mode = AgentRouteMode::DurableStreams;
                call.durable_streams = Some(DurableStreamRoutePolicy {
                    family_id: 37,
                    slots: vec![],
                    allow_external_writes: true,
                    allow_stream_delete: true,
                    allow_invocation_delete: true,
                    load: None,
                });
                route
            })
            .collect();
        let resolver = test_resolver(routes);
        let type_id = golem_common::model::type_id::TypeId::try_from(9u32).unwrap();
        let root = AgentId::random(type_id);
        let environment_id = EnvironmentId(Uuid::nil());
        let owner = |scope| {
            InvocationRequestKey::RouteSession {
                scope,
                key: IdempotencyKey::new("session".into()),
            }
            .owner_key("run")
        };
        let expected_scope = golem_common::model::durable_stream::durable_stream_route_scope(
            &EnvironmentId(Uuid::nil()).to_string(),
            &DeploymentRevision::INITIAL.to_string(),
            "37",
        );
        for (index, (method, path)) in endpoints.iter().enumerate() {
            let request = poem::Request::builder()
                .method(method.parse().unwrap())
                .uri(path.parse().unwrap())
                .header("host", "example.com")
                .finish();
            let mut resolved = resolver.resolve_matching_route(&request).await.unwrap();
            assert_eq!(resolved.route.route_id, 37 + index as i32);
            let scope = route_scope(&resolved);
            assert_eq!(scope, expected_scope);
            assert_eq!(owner(scope.clone()), owner(expected_scope.clone()));
            assert_eq!(
                AgentId::durable_stream_session(environment_id, type_id, &scope, "session"),
                AgentId::durable_stream_session(
                    environment_id,
                    type_id,
                    &expected_scope,
                    "session"
                )
            );
            let fork = AgentId::durable_stream_fork(resolved.route.environment_id, root, "fork");

            for dimension in ["environment", "revision", "family"] {
                let route = &resolved.route;
                let super::super::RichRouteBehaviour::CallAgent(call) = &route.behavior else {
                    unreachable!()
                };
                let mut call = call.clone();
                if dimension == "family" {
                    call.durable_streams.as_mut().unwrap().family_id += 1;
                }
                let isolated = RichCompiledRoute {
                    account_id: route.account_id,
                    account_email: route.account_email.clone(),
                    environment_id: if dimension == "environment" {
                        EnvironmentId::new()
                    } else {
                        EnvironmentId(Uuid::nil())
                    },
                    deployment_revision: if dimension == "revision" {
                        DeploymentRevision::INITIAL.next().unwrap()
                    } else {
                        DeploymentRevision::INITIAL
                    },
                    route_id: route.route_id,
                    route_match: route.route_match.clone(),
                    path: route.path.clone(),
                    behavior: super::super::RichRouteBehaviour::CallAgent(call),
                    security: route.security.clone(),
                    cors: route.cors.clone(),
                };
                resolved.route = Arc::new(isolated);
                let isolated_scope = route_scope(&resolved);
                assert_ne!(isolated_scope, expected_scope, "{dimension}");
                assert_ne!(owner(isolated_scope.clone()), owner(expected_scope.clone()));
                // A fork name names one fork of the root in every revision and route family.
                assert_eq!(
                    AgentId::durable_stream_fork(resolved.route.environment_id, root, "fork")
                        == fork,
                    dimension != "environment",
                    "{dimension}"
                );
                assert_ne!(
                    AgentId::durable_stream_session(
                        environment_id,
                        type_id,
                        &isolated_scope,
                        "session"
                    ),
                    AgentId::durable_stream_session(
                        environment_id,
                        type_id,
                        &expected_scope,
                        "session"
                    ),
                    "{dimension}"
                );
            }
        }
    }

    #[test]
    async fn session_id_errors_have_a_problem_body_but_other_stream_errors_are_unchanged() {
        for (details, expected, problem) in [
            (
                "IdempotencyConflict: invocation identity was already accepted with a different request",
                StatusCode::UNPROCESSABLE_ENTITY,
                Some((422, "idempotency-key-conflict")),
            ),
            (
                "IdempotencyConflict: runtime card changed",
                StatusCode::UNPROCESSABLE_ENTITY,
                Some((422, "idempotency-key-conflict")),
            ),
            (
                "IdempotencyKeyExpired: the session has expired",
                StatusCode::CONFLICT,
                Some((409, "idempotency-key-expired")),
            ),
            (
                "NotFound: session is unavailable",
                StatusCode::NOT_FOUND,
                None,
            ),
            (
                "StaleEpoch: stale attachment",
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                "InvalidAttachmentState: active attachment",
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                "InputConflict: input changed",
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                "invalid IdempotencyConflict: other validation",
                StatusCode::BAD_REQUEST,
                None,
            ),
        ] {
            let error = RequestHandlerError::AgentInvocationFailed(WorkerServiceError::GolemError(
                WorkerExecutorError::invalid_request(details),
            ));
            let response = error_response(error).unwrap();
            assert_eq!(response.status, expected, "{details}");
            assert!(!response.headers.contains_key(http::header::RETRY_AFTER));
            match (response.body, problem) {
                (ResponseBody::PoemBody { body, content_type }, Some((status, error))) => {
                    assert_eq!(content_type, Some("application/problem+json"));
                    let body: serde_json::Value =
                        serde_json::from_slice(&body.into_vec().await.unwrap()).unwrap();
                    assert_eq!(
                        body,
                        serde_json::json!({
                            "type": "about:blank",
                            "status": status,
                            "error": error,
                        }),
                        "{details}"
                    );
                }
                (ResponseBody::NoBody, None) => {}
                _ => panic!("unexpected body for {details}"),
            }
        }
        let full = error_response(RequestHandlerError::AgentInvocationFailed(
            WorkerServiceError::GolemError(WorkerExecutorError::PendingBoundFull {
                agent_id: golem_common::model::AgentId::from_parts(7, 3),
                retry_after_seconds: 4,
            }),
        ))
        .unwrap();
        assert_eq!(full.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            full.headers
                .get(&http::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("4"),
            "the pending bound's delay, not the load-rejection constant"
        );
    }

    #[test]
    async fn selector_resource_urls_canonicalize_identity_and_omit_other_queries() {
        use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
        use golem_service_base::custom_api::RouteBehaviour;
        let p = "550e8400-e29b-41d4-a716-446655440000";
        for path_selector in [false, true] {
            let path = if path_selector {
                "/base/{tenant}/literal/{instance}/run"
            } else {
                "/base/{tenant}/run"
            };
            let mut compiled = test_route(1, path, Some("PUT"), "typed");
            let RouteBehaviour::CallAgent(call) = &mut compiled.behavior else {
                unreachable!()
            };
            call.agent_selection = if path_selector {
                AgentSelection::Path { index: 1.into() }
            } else {
                AgentSelection::Query {
                    name: "instance".into(),
                }
            };
            let behaviour = call.clone();
            let resolver = test_resolver(vec![compiled]);
            for present in [false, true] {
                if path_selector && !present {
                    continue;
                }
                let base = if path_selector {
                    format!("/base/west/literal/{}/run", p.to_uppercase())
                } else {
                    "/base/west/run".into()
                };
                let query = if present && !path_selector {
                    format!(
                        "%69nstance={}&offset=now&live=long-poll&cursor=ignored&count=17",
                        p.to_uppercase()
                    )
                } else {
                    "offset=now&count=17".into()
                };
                let request = RichRequest::new(
                    poem::Request::builder()
                        .method(Method::PUT)
                        .uri(format!("{base}?{query}").parse().unwrap())
                        .header("host", "example.com")
                        .finish(),
                );
                let resolved = resolver
                    .resolve_matching_route(&request.underlying)
                    .await
                    .unwrap();
                let session_path = format!("{base}/invocations/s1");
                if !present {
                    assert!(matches!(
                        resource_url(&request, &resolved, &behaviour, &session_path),
                        Err(RequestHandlerError::MissingValue {
                            expected: "agent ID query selector"
                        })
                    ));
                    continue;
                }
                let url = resource_url(&request, &resolved, &behaviour, &session_path).unwrap();
                let expected = if path_selector {
                    format!("/base/west/literal/{p}/run/invocations/s1")
                } else {
                    format!("/base/west/run/invocations/s1?instance={p}")
                };
                assert_eq!(url, expected);
                let target_path = format!("{base}/forks/alternate/invocations/s1/streams/events");
                let fork_url = resource_url(&request, &resolved, &behaviour, &target_path).unwrap();
                assert_eq!(
                    fork_url,
                    expected.replace(
                        "/invocations/s1",
                        "/forks/alternate/invocations/s1/streams/events"
                    )
                );
            }
        }
    }

    #[test]
    fn load_rejections_include_retry_after() {
        for rejection in [
            LoadRejection::PerStreamReaders,
            LoadRejection::PerNodeReaders,
            LoadRejection::CatchUpRate,
            LoadRejection::AppendRate,
        ] {
            let response = rejection_response(rejection);
            assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(
                response
                    .headers
                    .get(&http::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok()),
                Some("1")
            );
        }
    }

    #[test]
    fn suffix_uses_compiled_base_capture_count() {
        let mut captured = vec!["tenant".into(), "base-session".into()];
        assert!(classify(2, &captured).session.is_none());
        captured.push("actual-session".into());
        let session = classify(2, &captured);
        assert_eq!(session.session.as_deref(), Some("actual-session"));
        assert!(session.slot.is_none());
        captured.push("$result".into());
        let stream = classify(2, &captured);
        assert_eq!(stream.session.as_deref(), Some("actual-session"));
        assert_eq!(stream.slot.as_deref(), Some("$result"));
        assert!(!stream.reserved);
        captured[3] = "__ds-control".into();
        assert!(classify(2, &captured).reserved);
    }

    #[test]
    fn base_path_ending_in_forks_variable_is_not_a_fork_suffix() {
        use golem_service_base::custom_api::PathSegment::{Literal, Variable};

        let base = vec![
            Literal {
                value: "forks".into(),
            },
            Variable {
                display_name: "fork".into(),
            },
        ];
        let session = base
            .iter()
            .cloned()
            .chain([
                Literal {
                    value: "invocations".into(),
                },
                Variable {
                    display_name: "session".into(),
                },
            ])
            .collect::<Vec<_>>();
        let slot = session
            .iter()
            .cloned()
            .chain([
                Literal {
                    value: "streams".into(),
                },
                Variable {
                    display_name: "slot".into(),
                },
            ])
            .collect::<Vec<_>>();
        let fork_session = base
            .iter()
            .cloned()
            .chain([
                Literal {
                    value: "forks".into(),
                },
                Variable {
                    display_name: "fork".into(),
                },
                Literal {
                    value: "invocations".into(),
                },
                Variable {
                    display_name: "session".into(),
                },
            ])
            .collect::<Vec<_>>();
        let fork_slot = fork_session
            .iter()
            .cloned()
            .chain([
                Literal {
                    value: "streams".into(),
                },
                Variable {
                    display_name: "slot".into(),
                },
            ])
            .collect::<Vec<_>>();

        let classified = classify_route(1, &["base".into()], &base);
        assert!(classified.fork.is_none());
        assert!(classified.session.is_none());

        let classified = classify_route(1, &["base".into(), "session".into()], &session);
        assert!(classified.fork.is_none());
        assert_eq!(classified.session.as_deref(), Some("session"));

        let classified =
            classify_route(1, &["base".into(), "session".into(), "slot".into()], &slot);
        assert!(classified.fork.is_none());
        assert_eq!(classified.session.as_deref(), Some("session"));
        assert_eq!(classified.slot.as_deref(), Some("slot"));

        let classified = classify_route(
            1,
            &["base".into(), "fork".into(), "session".into()],
            &fork_session,
        );
        assert_eq!(classified.fork.as_deref(), Some("fork"));
        assert_eq!(classified.session.as_deref(), Some("session"));

        let classified = classify_route(
            1,
            &[
                "base".into(),
                "fork".into(),
                "session".into(),
                "slot".into(),
            ],
            &fork_slot,
        );
        assert_eq!(classified.fork.as_deref(), Some("fork"));
        assert_eq!(classified.session.as_deref(), Some("session"));
        assert_eq!(classified.slot.as_deref(), Some("slot"));
    }

    #[test]
    fn redeployed_route_does_not_inherit_an_old_reader_budget() {
        let environment_id = EnvironmentId::new();
        let agent_id = AgentId::from_parts(9, 1);
        let old_key = route_stream_load_key(
            environment_id,
            DeploymentRevision::INITIAL,
            7,
            &agent_id,
            "session",
            "$result",
        );
        let new_key = route_stream_load_key(
            environment_id,
            DeploymentRevision::INITIAL.next().unwrap(),
            7,
            &agent_id,
            "session",
            "$result",
        );
        let limiter = DurableStreamLoadLimiter::new(Default::default());
        let old_reader = limiter.try_acquire_reader(&old_key, Some(1)).unwrap();
        let new_reader = limiter.try_acquire_reader(&new_key, Some(1)).unwrap();

        drop((old_reader, new_reader));
    }

    #[test]
    fn allow_is_derived_from_resource_direction_and_route_policy() {
        let mut policy = DurableStreamRoutePolicy {
            family_id: 0,
            slots: vec![
                DurableStreamSlot {
                    canonical_name: "input".into(),
                    public_name: "requests".into(),
                    direction: DurableStreamSlotDirection::Input,
                    content_type: "application/json".into(),
                    representation: DurableStreamRepresentation::Json,
                },
                DurableStreamSlot {
                    canonical_name: "$result".into(),
                    public_name: "responses".into(),
                    direction: DurableStreamSlotDirection::Output,
                    content_type: "application/json".into(),
                    representation: DurableStreamRepresentation::Json,
                },
            ],
            allow_external_writes: false,
            allow_stream_delete: false,
            allow_invocation_delete: false,
            load: None,
        };
        let suffix = |fork: bool, session: bool, slot: Option<&str>| Suffix {
            fork: fork.then(|| "fork".into()),
            session: session.then(|| "session".into()),
            slot: slot.map(Into::into),
            reserved: false,
        };

        assert_eq!(
            allowed_methods(&suffix(false, false, None), &policy),
            ["PUT"]
        );
        assert_eq!(
            allowed_methods(&suffix(false, true, None), &policy),
            ["PUT", "HEAD", "GET"]
        );
        assert_eq!(
            allowed_methods(&suffix(true, true, None), &policy),
            ["HEAD", "GET"]
        );
        assert_eq!(
            allowed_methods(&suffix(false, true, Some("input")), &policy),
            ["PUT", "HEAD", "GET"]
        );

        policy.allow_external_writes = true;
        policy.allow_stream_delete = true;
        policy.allow_invocation_delete = true;
        assert_eq!(
            allowed_methods(&suffix(false, true, None), &policy),
            ["PUT", "HEAD", "GET", "DELETE"]
        );
        assert_eq!(
            allowed_methods(&suffix(false, true, Some("input")), &policy),
            ["PUT", "HEAD", "GET", "DELETE", "POST"]
        );
        assert_eq!(
            allowed_methods(&suffix(true, true, Some("input")), &policy),
            ["PUT", "HEAD", "GET", "DELETE", "POST"]
        );
        assert_eq!(
            allowed_methods(&suffix(false, true, Some("$result")), &policy),
            ["PUT", "HEAD", "GET", "DELETE"]
        );
    }
}
