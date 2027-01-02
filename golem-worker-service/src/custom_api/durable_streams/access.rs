// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

//! The access decisions of Durable Streams requests. Each request decides for the route caller
//! before any effect, and a denial answers as an unknown session does.

use super::super::call_agent::caller_from_request;
use super::super::error::RequestHandlerError;
use super::super::route_authority::RouteDenial;
use super::super::route_resolver::ResolvedRouteEntry;
use super::super::{RichRequest, RouteExecutionResult};
use super::{DurableStreamsHandler, response};
use crate::denials::StreamReadDenials;
use golem_api_grpc::proto::golem::worker::InvocationStart;
use golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess;
use golem_common::model::authority::{
    AgentTarget, AgentVerb, AuthorizationRequest, CatalogOperation, DesignatedKind,
    InvocationOwner, InvocationTarget, InvocationVerb, Operation, OperationPart,
    OperationShapeError, Resource, StreamTarget, Target,
};
use golem_common::model::durable_stream::StreamId;
use golem_common::model::{AgentFingerprint, AgentId, InvocationId};
use golem_service_base::custom_api::CallAgentBehaviour;
use golem_service_base::model::auth::denial::{DenialRenderer, UnknownId};
use http::{HeaderValue, StatusCode};

impl DurableStreamsHandler {
    /// Decides whether the route caller may start the route's method on the agent that the route
    /// selects, and may also cancel the started invocation when the request sets an expiry
    /// policy. An allow binds `start` to the agent fingerprint that the decision used, so the
    /// executor refuses the start when the agent changed after the decision. A decision on a
    /// missing agent names no fingerprint, so only a grant that covers every incarnation of the
    /// agent allows it, and the start then accepts whichever incarnation exists. Returns the
    /// answer of a denial.
    pub(super) async fn decide_start(
        &self,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        agent_id: &AgentId,
        sets_expiry: bool,
        start: &mut InvocationStart,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        let fingerprint = self
            .worker_service
            .current_agent_fingerprint(agent_id, route.route.environment_id)
            .await?;
        let agent = Target::Agent(agent_target(route, behaviour, agent_id, fingerprint));
        let method = Resource::Method(behaviour.method_name.clone());
        let operation = if sets_expiry {
            Operation::new(
                CatalogOperation::CreateExpiringSession,
                vec![
                    OperationPart::new(AgentVerb::Invoke, method, agent.clone()),
                    OperationPart::new(InvocationVerb::Cancel, Resource::None, agent),
                ],
            )
        } else {
            Operation::single(CatalogOperation::InvokeAgent, method, agent)
        };
        let denied = self
            .decide(
                request,
                operation,
                vec![UnknownId::new(DesignatedKind::Agent, agent_id)],
            )
            .await?;
        if denied.is_none() {
            start.expected_callee_fingerprint = fingerprint.map(|fingerprint| fingerprint.0.into());
        }
        Ok(denied)
    }

    /// Decides whether the route caller may read what `resolved` describes: its stream, or its
    /// invocation when `resolved` is the session or a slot without a stream. `resolved` is a
    /// read that changed nothing. Returns the answer of a denial.
    pub(super) async fn decide_read(
        &self,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        agent_id: &AgentId,
        resolved: &ReadStreamSlotSuccess,
        stream: bool,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        self.decide_slot_access(
            request,
            route,
            behaviour,
            agent_id,
            resolved,
            stream.then_some(CatalogOperation::ReadStream),
            CatalogOperation::ReadInvocation,
        )
        .await
    }

    pub(super) async fn decide_append(
        &self,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        agent_id: &AgentId,
        resolved: &ReadStreamSlotSuccess,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        self.decide_slot_access(
            request,
            route,
            behaviour,
            agent_id,
            resolved,
            Some(CatalogOperation::AppendStream),
            CatalogOperation::SendInvocationInput,
        )
        .await
    }

    async fn decide_slot_access(
        &self,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        agent_id: &AgentId,
        resolved: &ReadStreamSlotSuccess,
        stream_operation: Option<CatalogOperation>,
        invocation_operation: CatalogOperation,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        let invocation = invocation_target(route, behaviour, agent_id, resolved)?;
        let mut designated = invocation_designated(agent_id, &invocation);
        match resolved.stream_id.zip(stream_operation) {
            Some((stream_id, operation)) => {
                let stream_id = StreamId(stream_id.into());
                designated.push(UnknownId::new(DesignatedKind::Stream, stream_id.0));
                self.decide(
                    request,
                    Operation::single(
                        operation,
                        Resource::None,
                        Target::Stream(StreamTarget {
                            stream_id,
                            owner: invocation,
                        }),
                    ),
                    designated,
                )
                .await
            }
            None => {
                self.decide(
                    request,
                    Operation::single(
                        invocation_operation,
                        Resource::None,
                        Target::Invocation(invocation),
                    ),
                    designated,
                )
                .await
            }
        }
    }

    /// Decides whether the route caller may delete a slot of the session that `resolved`
    /// describes. Deleting an input slot ends the invocation's input, so it needs `send`.
    /// Deleting an output slot needs `cancel`. The direction is the one in the invocation's pinned
    /// schema, because the delete acts on that slot. Returns the answer of a denial.
    pub(super) async fn decide_slot_delete(
        &self,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        agent_id: &AgentId,
        resolved: &ReadStreamSlotSuccess,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        let invocation = invocation_target(route, behaviour, agent_id, resolved)?;
        let designated = invocation_designated(agent_id, &invocation);
        let operation = if resolved.writable {
            CatalogOperation::SendInvocationInput
        } else {
            CatalogOperation::CancelInvocation
        };
        self.decide(
            request,
            Operation::single(operation, Resource::None, Target::Invocation(invocation)),
            designated,
        )
        .await
    }

    async fn decide(
        &self,
        request: &RichRequest,
        operation: Result<Operation, OperationShapeError>,
        designated: Vec<UnknownId>,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        let decision = AuthorizationRequest::new(
            caller_from_request(request)?,
            operation.map_err(|error| anyhow::anyhow!("invalid route operation: {error:?}"))?,
        );
        Ok(match self.route_authority.decide(&decision).await {
            Ok(_) => None,
            Err(RouteDenial::Denied(denial)) => {
                Some(StreamReadDenials.render(&denial, &designated))
            }
            Err(RouteDenial::AuditUnavailable(unavailable)) => {
                let mut result = response(StatusCode::SERVICE_UNAVAILABLE);
                result.headers.insert(
                    http::header::RETRY_AFTER,
                    HeaderValue::from(unavailable.retry_after.as_secs()),
                );
                Some(result)
            }
        })
    }
}

/// The invocation of the session that `resolved` describes.
fn invocation_target(
    route: &ResolvedRouteEntry,
    behaviour: &CallAgentBehaviour,
    agent_id: &AgentId,
    resolved: &ReadStreamSlotSuccess,
) -> Result<InvocationTarget, RequestHandlerError> {
    let invocation_id = InvocationId(
        resolved
            .invocation_key
            .ok_or_else(|| anyhow::anyhow!("stream session has no invocation identity"))?
            .into(),
    );
    let fingerprint = resolved
        .agent_fingerprint
        .ok_or_else(|| anyhow::anyhow!("stream session has no agent fingerprint"))?;
    Ok(InvocationTarget {
        invocation_id,
        owner: InvocationOwner::Agent(agent_target(
            route,
            behaviour,
            agent_id,
            Some(AgentFingerprint(fingerprint.into())),
        )),
    })
}

fn invocation_designated(agent_id: &AgentId, invocation: &InvocationTarget) -> Vec<UnknownId> {
    vec![
        UnknownId::new(DesignatedKind::Agent, agent_id),
        UnknownId::new(DesignatedKind::Invocation, invocation.invocation_id.0),
    ]
}

fn agent_target(
    route: &ResolvedRouteEntry,
    behaviour: &CallAgentBehaviour,
    agent_id: &AgentId,
    fingerprint: Option<AgentFingerprint>,
) -> AgentTarget {
    AgentTarget {
        environment_id: route.route.environment_id,
        agent_type: behaviour.agent_type.clone(),
        agent_id: *agent_id,
        fingerprint,
    }
}
