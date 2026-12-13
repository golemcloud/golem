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
    AgentTarget, AuthorizationRequest, CatalogOperation, DesignatedKind, InvocationOwner,
    InvocationTarget, Operation, Resource, StreamTarget, Target,
};
use golem_common::model::durable_stream::StreamId;
use golem_common::model::{AgentFingerprint, AgentId, InvocationId};
use golem_service_base::custom_api::CallAgentBehaviour;
use golem_service_base::model::auth::denial::{DenialRenderer, UnknownId};
use http::{HeaderValue, StatusCode};

impl DurableStreamsHandler {
    /// Decides whether the route caller may start the route's method on the agent that the route
    /// selects. An allow binds `start` to the agent fingerprint that the decision used, so the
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
        start: &mut InvocationStart,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        let fingerprint = self
            .worker_service
            .current_agent_fingerprint(agent_id, route.route.environment_id)
            .await?;
        let agent = agent_target(route, behaviour, agent_id, fingerprint);
        let denied = self
            .decide(
                request,
                CatalogOperation::InvokeAgent,
                Resource::Method(behaviour.method_name.clone()),
                Target::Agent(agent),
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
        let invocation_id = InvocationId(
            resolved
                .invocation_key
                .ok_or_else(|| anyhow::anyhow!("stream session has no invocation identity"))?
                .into(),
        );
        let fingerprint = resolved
            .agent_fingerprint
            .ok_or_else(|| anyhow::anyhow!("stream session has no agent fingerprint"))?;
        let invocation = InvocationTarget {
            invocation_id,
            owner: InvocationOwner::Agent(agent_target(
                route,
                behaviour,
                agent_id,
                Some(AgentFingerprint(fingerprint.into())),
            )),
        };
        let mut designated = vec![
            UnknownId::new(DesignatedKind::Agent, agent_id),
            UnknownId::new(DesignatedKind::Invocation, invocation_id.0),
        ];
        match resolved.stream_id.filter(|_| stream) {
            Some(stream_id) => {
                let stream_id = StreamId(stream_id.into());
                designated.push(UnknownId::new(DesignatedKind::Stream, stream_id.0));
                self.decide(
                    request,
                    CatalogOperation::ReadStream,
                    Resource::None,
                    Target::Stream(StreamTarget {
                        stream_id,
                        owner: invocation,
                    }),
                    designated,
                )
                .await
            }
            None => {
                self.decide(
                    request,
                    CatalogOperation::ReadInvocation,
                    Resource::None,
                    Target::Invocation(invocation),
                    designated,
                )
                .await
            }
        }
    }

    async fn decide(
        &self,
        request: &RichRequest,
        operation: CatalogOperation,
        resource: Resource,
        target: Target,
        designated: Vec<UnknownId>,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        let decision = AuthorizationRequest::new(
            caller_from_request(request)?,
            Operation::single(operation, resource, target)
                .map_err(|error| anyhow::anyhow!("invalid route operation: {error:?}"))?,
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
