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

//! The decision for requests on the HTTP routes of deployed agents.
//!
//! A route request has a [`Caller`](golem_common::model::caller::Caller) but no `AuthCtx`: in
//! 1.6 every route ran as `AuthCtx::System`. Each route edge builds its decision request for the
//! route caller and asks [`RouteAuthority::decide`] before any effect, then renders a denial with
//! the renderer of its surface.

#[cfg(test)]
mod tests;

use async_trait::async_trait;
use golem_common::model::authority::{
    AuthorizationRequest, Decision, Denial, Grantors, Scope, Target,
};
use golem_service_base::model::auth::Authorizer;
use golem_service_base::model::auth::audit::{AuditContext, AuditUnavailable, DecisionAudit};
use golem_service_base::model::auth::surface::Surface;
use std::sync::Arc;

/// Why a route request may not run.
#[derive(Debug, Clone, PartialEq)]
pub enum RouteDenial {
    /// The authorizer denied the request.
    Denied(Denial),
    /// The authorizer allowed the request, but its audit record could not be written.
    AuditUnavailable(AuditUnavailable),
}

/// The authorizer of route requests, with every decision audited at [`Surface::HttpRoute`].
pub struct RouteAuthority {
    authorizer: Arc<dyn Authorizer>,
    audit: DecisionAudit,
}

impl RouteAuthority {
    pub fn new(authorizer: Arc<dyn Authorizer>, audit: DecisionAudit) -> Self {
        Self { authorizer, audit }
    }

    /// The production route authority until the switch to the 2.0 card model. Every route path
    /// ran as `AuthCtx::System` in 1.6, and the compatibility authorizer allows such a path
    /// (A25), so no route answer changes.
    pub fn compatibility(audit: DecisionAudit) -> Self {
        Self::new(Arc::new(CompatibilityRouteAuthorizer), audit)
    }

    /// Decides `request` and writes its audit record before it answers.
    pub async fn decide(&self, request: &AuthorizationRequest) -> Result<Grantors, RouteDenial> {
        match self
            .audit
            .authorizer(self.authorizer.clone())
            .decide(request, &AuditContext::new(Surface::HttpRoute))
            .await
        {
            Ok(Decision::Allow(grantors)) => Ok(grantors),
            Ok(Decision::Deny(denial)) => Err(RouteDenial::Denied(denial)),
            Err(unavailable) => Err(RouteDenial::AuditUnavailable(unavailable)),
        }
    }
}

/// The production route authority, with its audit records kept in memory.
#[cfg(test)]
pub(crate) fn test_route_authority() -> Arc<RouteAuthority> {
    use crate::service::worker::test_audit::{TestAuditSink, audit_into};
    Arc::new(RouteAuthority::compatibility(audit_into(
        TestAuditSink::keeping(),
    )))
}

/// The compatibility answer for route requests: every route path ran as `AuthCtx::System` in
/// 1.6, and on such a path the compatibility authorizer allows (A25). The 2.0 card model replaces
/// it at the switch.
pub(crate) struct CompatibilityRouteAuthorizer;

#[async_trait]
impl Authorizer for CompatibilityRouteAuthorizer {
    async fn decide(&self, _request: &AuthorizationRequest) -> Decision {
        Decision::Allow(Grantors::default())
    }

    async fn filter(&self, _request: &AuthorizationRequest, targets: Vec<Target>) -> Vec<Target> {
        targets
    }

    async fn scope(&self, _request: &AuthorizationRequest) -> Scope {
        Scope {
            whole_environment: true,
            ..Scope::default()
        }
    }
}
