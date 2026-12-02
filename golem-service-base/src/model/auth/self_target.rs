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
mod tests {
    use super::*;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::authority::{
        AgentTarget, DesignatedKind, Grantors, InvocationTarget, Operation, Resource, ToolTarget,
    };
    use golem_common::model::caller::{
        AccountAuthentication, AccountPrincipal, AgentPrincipal, Caller, ToolPrincipal,
    };
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::tool::ToolName;
    use golem_common::model::{AgentFingerprint, AgentId, InvocationId};
    use test_r::test;
    use uuid::Uuid;

    /// Answers every decision the same way, and counts the decisions that reach it.
    struct Fixed(Decision, std::sync::atomic::AtomicUsize);

    impl Fixed {
        fn new(decision: Decision) -> Self {
            Self(decision, std::sync::atomic::AtomicUsize::new(0))
        }

        fn asked(&self) -> usize {
            self.1.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Authorizer for Fixed {
        async fn decide(&self, _request: &AuthorizationRequest) -> Decision {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0.clone()
        }

        async fn filter(
            &self,
            _request: &AuthorizationRequest,
            targets: Vec<Target>,
        ) -> Vec<Target> {
            targets
        }

        async fn scope(&self, _request: &AuthorizationRequest) -> Scope {
            Scope::default()
        }
    }

    fn environment(n: u128) -> EnvironmentId {
        EnvironmentId(Uuid::from_u128(0xe0 + n))
    }

    fn agent(environment_id: EnvironmentId, n: u128, fingerprint: u128) -> AgentTarget {
        AgentTarget {
            environment_id,
            agent_type: AgentTypeName("Worker".to_string()),
            agent_id: AgentId::from_parts(7, n),
            fingerprint: Some(AgentFingerprint(Uuid::from_u128(fingerprint))),
        }
    }

    fn target() -> AgentTarget {
        agent(environment(1), 1, 0xf1)
    }

    fn golem_tool() -> Principal {
        Principal::Tool(ToolPrincipal {
            issuer: "golem".to_string(),
            environment_id: environment(1),
            tool_name: ToolName::try_from("golem").unwrap(),
        })
    }

    /// The target agent itself, as its own host calls name it.
    fn target_itself() -> Principal {
        let target = target();
        Principal::Agent(AgentPrincipal::of_agent(
            "golem".to_string(),
            target.agent_id,
            target.fingerprint.unwrap(),
            target.agent_type,
            target.environment_id,
        ))
    }

    fn account() -> Principal {
        Principal::Account(AccountPrincipal {
            issuer: "golem".to_string(),
            account_id: AccountId(Uuid::from_u128(1)),
            authentication: AccountAuthentication::ApiToken,
        })
    }

    fn invocation_of(owner: InvocationOwner) -> InvocationTarget {
        InvocationTarget {
            invocation_id: InvocationId(Uuid::from_u128(0x1a)),
            owner,
        }
    }

    /// `operation` on the target agent, through `immediate`, for an invocation of `owner`.
    fn request(
        operation: CatalogOperation,
        immediate: Principal,
        owner: Option<InvocationOwner>,
    ) -> AuthorizationRequest {
        let caller = Caller::entry(account()).propagate(immediate);
        let request = AuthorizationRequest::new(
            caller,
            Operation::single(operation, Resource::None, Target::Agent(target())).unwrap(),
        );
        match owner {
            Some(owner) => request.with_invocation(invocation_of(owner)),
            None => request,
        }
    }

    const CONTROLS: [CatalogOperation; 4] = [
        CatalogOperation::DeleteAgent,
        CatalogOperation::RevertAgent,
        CatalogOperation::InterruptAgent,
        CatalogOperation::SimulateCrash,
    ];

    async fn decide(request: &AuthorizationRequest) -> (Decision, usize) {
        let rule = RefuseSelfTarget::new(Fixed::new(Decision::Allow(Grantors::default())));
        let decision = rule.decide(request).await;
        (decision, rule.inner().asked())
    }

    #[test]
    async fn a_control_of_the_invocations_own_agent_through_a_tool_is_refused() {
        for operation in CONTROLS {
            let (decision, asked) = decide(&request(
                operation,
                golem_tool(),
                Some(InvocationOwner::Agent(target())),
            ))
            .await;
            assert_eq!(decision, Decision::Deny(Denial::SelfTarget), "{operation}");
            assert_eq!(asked, 0, "{operation}");
        }
    }

    #[test]
    async fn the_owners_fingerprint_does_not_matter() {
        let stale_owner = agent(environment(1), 1, 0xf9);
        let (decision, _) = decide(&request(
            CatalogOperation::DeleteAgent,
            golem_tool(),
            Some(InvocationOwner::Agent(stale_owner)),
        ))
        .await;
        assert_eq!(decision, Decision::Deny(Denial::SelfTarget));
    }

    #[test]
    async fn the_agents_own_host_call_is_left_to_the_inner_authorizer() {
        for operation in CONTROLS {
            let (decision, asked) = decide(&request(
                operation,
                target_itself(),
                Some(InvocationOwner::Agent(target())),
            ))
            .await;
            assert_eq!(
                decision,
                Decision::Allow(Grantors::default()),
                "{operation}"
            );
            assert_eq!(asked, 1, "{operation}");
        }
    }

    #[test]
    async fn other_operations_owners_and_entry_points_are_left_to_the_inner_authorizer() {
        let other_agent = agent(environment(1), 2, 0xf2);
        let same_id_elsewhere = agent(environment(2), 1, 0xf1);
        let tool = ToolTarget {
            environment_id: environment(1),
            tool_name: ToolName::try_from("golem").unwrap(),
        };
        let cases = [
            request(
                CatalogOperation::ResumeAgent,
                golem_tool(),
                Some(InvocationOwner::Agent(target())),
            ),
            request(
                CatalogOperation::UpdateAgentRevision,
                golem_tool(),
                Some(InvocationOwner::Agent(target())),
            ),
            request(
                CatalogOperation::DeleteAgent,
                golem_tool(),
                Some(InvocationOwner::Agent(other_agent)),
            ),
            request(
                CatalogOperation::DeleteAgent,
                golem_tool(),
                Some(InvocationOwner::Agent(same_id_elsewhere)),
            ),
            request(
                CatalogOperation::DeleteAgent,
                golem_tool(),
                Some(InvocationOwner::Tool(tool)),
            ),
            request(CatalogOperation::DeleteAgent, golem_tool(), None),
            request(
                CatalogOperation::DeleteAgent,
                account(),
                Some(InvocationOwner::Agent(target())),
            ),
        ];
        for request in cases {
            let (decision, asked) = decide(&request).await;
            assert_eq!(
                decision,
                Decision::Allow(Grantors::default()),
                "{request:?}"
            );
            assert_eq!(asked, 1, "{request:?}");
        }
    }

    /// The refusal does not depend on the grants: a request that the grants also deny still
    /// learns the rule, not that the agent looks unknown.
    #[test]
    async fn the_refusal_comes_before_a_denial_of_the_inner_authorizer() {
        let rule = RefuseSelfTarget::new(Fixed::new(Decision::Deny(Denial::LooksUnknown {
            kind: DesignatedKind::Agent,
        })));
        let decision = rule
            .decide(&request(
                CatalogOperation::RevertAgent,
                golem_tool(),
                Some(InvocationOwner::Agent(target())),
            ))
            .await;
        assert_eq!(decision, Decision::Deny(Denial::SelfTarget));
    }
}
