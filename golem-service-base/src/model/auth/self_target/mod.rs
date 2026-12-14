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

use super::Authorizer;
use async_trait::async_trait;
use golem_common::model::authority::{
    AuthorizationRequest, CatalogOperation, Decision, Denial, InvocationOwner, Scope, Target,
};
use golem_common::model::caller::Principal;

/// An [`Authorizer`] that refuses an agent's management control of itself, and asks `A` for
/// every other request.
///
/// A request is refused with [`Denial::SelfTarget`] when all of these hold:
/// - its operation deletes, reverts, interrupts or crashes an agent;
/// - the owner of its attributed invocation is that agent (same environment and agent ID; the
///   fingerprint is ignored, because the calling incarnation is the current one);
/// - its immediate principal is a tool, so it comes through a management surface such as the
///   `golem` tool. An agent's own host calls have the agent as the immediate principal and stay
///   with `A`.
///
/// No grant removes the refusal, so it comes before `A`.
pub struct RefuseSelfTarget<A> {
    inner: A,
}

impl<A: Authorizer> RefuseSelfTarget<A> {
    pub fn new(inner: A) -> Self {
        Self { inner }
    }

    /// The authorizer that answers every request that this rule does not refuse.
    pub fn inner(&self) -> &A {
        &self.inner
    }
}

/// Whether `request` is an agent's management control of itself.
fn targets_itself(request: &AuthorizationRequest) -> bool {
    use CatalogOperation::*;
    if !matches!(
        request.operation.name(),
        DeleteAgent | RevertAgent | InterruptAgent | SimulateCrash
    ) || !matches!(request.caller.immediate, Principal::Tool(_))
    {
        return false;
    }
    let Some(InvocationOwner::Agent(owner)) = request.invocation.as_ref().map(|i| &i.owner) else {
        return false;
    };
    request.operation.parts().iter().any(|part| {
        matches!(
            &part.target,
            Target::Agent(target)
                if target.environment_id == owner.environment_id
                    && target.agent_id == owner.agent_id
        )
    })
}

#[async_trait]
impl<A: Authorizer> Authorizer for RefuseSelfTarget<A> {
    async fn decide(&self, request: &AuthorizationRequest) -> Decision {
        if targets_itself(request) {
            Decision::Deny(Denial::SelfTarget)
        } else {
            self.inner.decide(request).await
        }
    }

    /// Listings are not controls, so the rule leaves them to `A`.
    async fn filter(&self, request: &AuthorizationRequest, targets: Vec<Target>) -> Vec<Target> {
        self.inner.filter(request, targets).await
    }

    async fn scope(&self, request: &AuthorizationRequest) -> Scope {
        self.inner.scope(request).await
    }
}

#[cfg(test)]
mod tests;
