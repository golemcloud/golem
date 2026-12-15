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

use super::*;
use crate::service::worker::test_audit::{TEST_RETRY_AFTER, TestAuditSink, audit_into};
use async_trait::async_trait;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::authority::{
    AgentTarget, CatalogOperation, DesignatedKind, InvocationOwner, InvocationTarget, Operation,
    Resource, Scope, StreamTarget, Target,
};
use golem_common::model::caller::{Caller, Claims, Pair, Principal, UserPrincipal};
use golem_common::model::durable_stream::StreamId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentFingerprint, AgentId, InvocationId, Timestamp};
use golem_service_base::model::auth::audit::AuditOutcome;
use test_r::test;
use uuid::Uuid;

/// Denies every decision as an unknown stream, as a card model that denies would.
struct DenyingAuthorizer;

#[async_trait]
impl Authorizer for DenyingAuthorizer {
    async fn decide(&self, _request: &AuthorizationRequest) -> Decision {
        Decision::Deny(Denial::LooksUnknown {
            kind: DesignatedKind::Stream,
        })
    }

    async fn filter(&self, _request: &AuthorizationRequest, _targets: Vec<Target>) -> Vec<Target> {
        Vec::new()
    }

    async fn scope(&self, _request: &AuthorizationRequest) -> Scope {
        Scope::default()
    }
}

fn agent() -> AgentTarget {
    AgentTarget {
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
        agent_type: AgentTypeName("DurableStreamAgent".to_string()),
        agent_id: AgentId::from_parts(7, 0x71),
        fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf1))),
    }
}

fn signed_in() -> Caller {
    Caller::entry(Principal::User(UserPrincipal {
        pair: Pair::new("https://login.acme.example/", "ana"),
        claims: Claims::from_json(r#"{"sub":"ana"}"#.to_string()).unwrap(),
        authenticated_at: "2026-12-11T10:00:00.000Z".parse::<Timestamp>().unwrap(),
    }))
}

fn invoke(caller: Caller) -> AuthorizationRequest {
    AuthorizationRequest::new(
        caller,
        Operation::single(
            CatalogOperation::InvokeAgent,
            Resource::Method("echo".to_string()),
            Target::Agent(agent()),
        )
        .unwrap(),
    )
}

fn read_stream(caller: Caller) -> AuthorizationRequest {
    AuthorizationRequest::new(
        caller,
        Operation::single(
            CatalogOperation::ReadStream,
            Resource::None,
            Target::Stream(StreamTarget {
                stream_id: StreamId(Uuid::from_u128(0x5)),
                owner: InvocationTarget {
                    invocation_id: InvocationId(Uuid::from_u128(0x1)),
                    owner: InvocationOwner::Agent(agent()),
                },
            }),
        )
        .unwrap(),
    )
}

fn read_oplog(caller: Caller) -> AuthorizationRequest {
    AuthorizationRequest::new(
        caller,
        Operation::single(
            CatalogOperation::ReadAgentOplog,
            Resource::None,
            Target::Agent(agent()),
        )
        .unwrap(),
    )
}

#[test]
async fn the_compatibility_authority_allows_anonymous_and_signed_in_route_callers() {
    let sink = TestAuditSink::keeping();
    let authority = RouteAuthority::compatibility(audit_into(sink.clone()));

    for caller in [Caller::anonymous(), signed_in()] {
        for request in [invoke(caller.clone()), read_stream(caller)] {
            assert_eq!(authority.decide(&request).await, Ok(Grantors::default()));
        }
    }
    // Invocations and stream reads are audited only when they are denied.
    assert!(sink.records().is_empty());
}

#[test]
async fn a_denial_is_returned_and_audited_at_the_route_surface() {
    let sink = TestAuditSink::keeping();
    let authority = RouteAuthority::new(Arc::new(DenyingAuthorizer), audit_into(sink.clone()));

    let denial = authority.decide(&read_stream(Caller::anonymous())).await;

    assert_eq!(
        denial,
        Err(RouteDenial::Denied(Denial::LooksUnknown {
            kind: DesignatedKind::Stream
        }))
    );
    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].surface, Surface::HttpRoute.label());
    assert_eq!(records[0].operation, "read-stream");
    assert_eq!(
        records[0].outcome,
        AuditOutcome::LooksUnknown {
            kind: "stream".to_string()
        }
    );
}

#[test]
async fn an_allowed_operation_whose_record_cannot_be_written_does_not_run() {
    // Reading an agent's oplog is chosen only because it is audited when allowed; the route
    // operations of today are audited only when denied.
    let authority = RouteAuthority::compatibility(audit_into(TestAuditSink::failing()));

    assert_eq!(
        authority.decide(&read_oplog(Caller::anonymous())).await,
        Err(RouteDenial::AuditUnavailable(AuditUnavailable {
            retry_after: TEST_RETRY_AFTER
        }))
    );
}
