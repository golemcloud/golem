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
use golem_common::base_model::caller::{
    AccountAuthentication, AccountPrincipal, Caller, Principal,
};
use golem_common::base_model::{AgentFingerprint, AgentId};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::authority::{
    AgentTarget, AuthorizationRequest, CatalogOperation, Decision, Denial, DesignatedKind,
    Operation, Resource, Target,
};
use golem_common::model::card::owner::AgentOwnerPattern;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    AgentResourcePattern, AgentVerb, ClassPermissionTarget, EffectiveSurface, PartChecks,
    PermissionTarget, parse_permission,
};
use golem_common::model::environment::EnvironmentId;
use test_r::test;
use uuid::Uuid;

const OWNER: &str = "acme/shop/prod/cart";

fn agent(n: u128) -> AgentTarget {
    AgentTarget {
        environment_id: EnvironmentId(Uuid::from_u128(0xe1)),
        agent_type: AgentTypeName("Cart".to_string()),
        agent_id: AgentId::from_parts(7, n),
        fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf0 + n))),
    }
}

fn agent_check(owner: &str, verb: AgentVerb, resource: AgentResourcePattern) -> PermissionTarget {
    PermissionTarget::Agent(ClassPermissionTarget {
        owner: AgentOwnerPattern::parse(owner).unwrap(),
        verb: Some(verb),
        resource,
    })
}

/// The 1.6 check `agent : <verb> : <resource>` on agent `n`.
fn check(n: u128, verb: AgentVerb, resource: AgentResourcePattern) -> PermissionTarget {
    agent_check(
        &format!("{OWNER}/{}", AgentId::from_parts(7, n)),
        verb,
        resource,
    )
}

fn method(name: &str) -> AgentResourcePattern {
    AgentResourcePattern::Method(golem_common::model::card::AgentMethodName(name.to_string()))
}

fn user(grants: &[&str]) -> AuthCtx {
    let grants = grants
        .iter()
        .map(|text| parse_permission(text).unwrap())
        .collect::<Vec<_>>();
    let surface = EffectiveSurface::from_grants(
        &grants,
        &[],
        &[],
        &[],
        &RecipientPattern::parse("acme").unwrap(),
    )
    .unwrap();
    AuthCtx::agent_with_effective_surface(
        AccountId(Uuid::from_u128(1)),
        golem_common::model::account::AccountEmail::new("acme@example.com".to_string()),
        surface,
    )
}

fn caller() -> Caller {
    Caller::entry(Principal::Account(AccountPrincipal {
        issuer: "golem".to_string(),
        account_id: AccountId(Uuid::from_u128(1)),
        authentication: AccountAuthentication::ApiToken,
    }))
}

fn request(
    operation: CatalogOperation,
    resource: Resource,
    target: AgentTarget,
) -> AuthorizationRequest {
    AuthorizationRequest::new(
        caller(),
        Operation::single(operation, resource, Target::Agent(target)).unwrap(),
    )
}

fn invoke(n: u128) -> AuthorizationRequest {
    request(
        CatalogOperation::InvokeAgent,
        Resource::Method("increment".to_string()),
        agent(n),
    )
}

#[test]
async fn the_system_context_is_allowed_without_checks() {
    let system = AuthCtx::System;
    let authorizer = CompatibilityAuthorizer::new(&system, vec![PartChecks::Checks(Vec::new())]);
    assert!(matches!(
        authorizer.decide(&invoke(1)).await,
        Decision::Allow(_)
    ));
}

#[test]
async fn decide_answers_from_the_checks_of_the_call_site() {
    let auth = user(&["agent(acme/shop/prod/cart/*) @ acme : invoke : increment"]);
    let allowed = CompatibilityAuthorizer::new(
        &auth,
        vec![vec![check(1, AgentVerb::Invoke, method("increment"))].into()],
    );
    assert!(matches!(
        allowed.decide(&invoke(1)).await,
        Decision::Allow(_)
    ));

    let denied = CompatibilityAuthorizer::new(
        &auth,
        vec![vec![check(1, AgentVerb::Invoke, method("decrement"))].into()],
    );
    assert_eq!(
        denied.decide(&invoke(1)).await,
        Decision::Deny(Denial::LooksUnknown {
            kind: DesignatedKind::Agent
        })
    );
}

#[test]
async fn filter_keeps_the_rows_whose_checks_allow_and_drops_rows_without_checks() {
    let auth = user(&[&format!(
        "agent({OWNER}/{}) @ acme : view :",
        AgentId::from_parts(7, 1)
    )]);
    let authorizer = CompatibilityAuthorizer::new(&auth, vec![]).with_row_checks([
        (
            Target::Agent(agent(1)),
            vec![check(1, AgentVerb::View, AgentResourcePattern::Empty)],
        ),
        (
            Target::Agent(agent(2)),
            vec![check(2, AgentVerb::View, AgentResourcePattern::Empty)],
        ),
    ]);
    let kept = authorizer
        .filter(
            &agent_listing(),
            vec![
                Target::Agent(agent(1)),
                Target::Agent(agent(2)),
                Target::Agent(agent(3)),
            ],
        )
        .await;
    assert_eq!(kept, vec![Target::Agent(agent(1))]);
}

#[test]
async fn filter_drops_a_row_that_the_row_operation_refuses() {
    let auth = user(&[&format!(
        "agent({OWNER}/{}) @ acme : view :",
        AgentId::from_parts(7, 1)
    )]);
    let allowed = vec![check(1, AgentVerb::View, AgentResourcePattern::Empty)];
    let authorizer = CompatibilityAuthorizer::new(&auth, vec![]).with_row_checks([
        (Target::Agent(agent(1)), allowed.clone()),
        (prod(), allowed),
    ]);
    let kept = authorizer
        .filter(&agent_listing(), vec![Target::Agent(agent(1)), prod()])
        .await;
    assert_eq!(kept, vec![Target::Agent(agent(1))]);
}

/// The environment of the agent fixtures.
fn prod() -> Target {
    Target::Environment(golem_common::model::authority::EnvironmentTarget {
        account_id: AccountId(Uuid::from_u128(1)),
        application_id: golem_common::model::application::ApplicationId(Uuid::from_u128(2)),
        environment_id: EnvironmentId(Uuid::from_u128(0xe1)),
    })
}

/// The listing of the agents of `prod()`, as the worker service builds it.
fn agent_listing() -> AuthorizationRequest {
    AuthorizationRequest::new(
        caller(),
        Operation::single(CatalogOperation::ListAgents, Resource::None, prod()).unwrap(),
    )
}

#[test]
async fn scope_names_the_agent_types_whose_checks_allow() {
    let auth = user(&[&format!("agent({OWNER}/*) @ acme : view :")]);
    let authorizer = CompatibilityAuthorizer::new(&auth, vec![]).with_type_checks([
        (
            AgentTypeName("Cart".to_string()),
            vec![agent_check(
                &format!("{OWNER}/*"),
                AgentVerb::View,
                AgentResourcePattern::Empty,
            )],
        ),
        (
            AgentTypeName("Billing".to_string()),
            vec![agent_check(
                "acme/shop/prod/billing/*",
                AgentVerb::View,
                AgentResourcePattern::Empty,
            )],
        ),
    ]);
    let scope = authorizer.scope(&agent_listing()).await;
    assert!(!scope.whole_environment);
    assert_eq!(scope.agent_types, vec![AgentTypeName("Cart".to_string())]);
}

#[test]
fn the_entry_caller_is_the_account_in_both_roles() {
    assert_eq!(user(&[]).entry_caller("golem"), caller());
}

#[test]
async fn under_impersonation_the_admin_is_the_caller_and_the_target_account_decides() {
    let admin = AccountId(Uuid::from_u128(9));
    let surface = EffectiveSurface::from_grants(
        &[parse_permission("agent(acme/shop/prod/cart/*) @ acme : invoke : increment").unwrap()],
        &[],
        &[],
        &[],
        &RecipientPattern::parse("acme").unwrap(),
    )
    .unwrap();
    let auth = AuthCtx::admin_impersonation(
        admin,
        AccountId(Uuid::from_u128(1)),
        golem_common::model::account::AccountEmail::new("acme@example.com".to_string()),
        std::collections::BTreeSet::new(),
        golem_common::model::plan::PlanId(Uuid::from_u128(3)),
        surface,
    );

    let operation = invoke(1).operation;
    let request = auth.entry_request("golem", operation.clone());
    assert_eq!(
        request.caller,
        Caller::entry(Principal::Account(AccountPrincipal {
            issuer: "golem".to_string(),
            account_id: admin,
            authentication: AccountAuthentication::ApiToken,
        }))
    );
    assert!(request.principal.same_record(&caller().immediate));
    // The caller that the request passes on to the agent stays the target account.
    assert_eq!(auth.entry_caller("golem"), caller());
    let authorizer = CompatibilityAuthorizer::new(
        &auth,
        vec![vec![check(1, AgentVerb::Invoke, method("increment"))].into()],
    );
    assert!(matches!(
        authorizer.decide(&request).await,
        Decision::Allow(_)
    ));
}

#[test]
fn without_impersonation_the_account_asks_on_its_own_authority() {
    let request = user(&[]).entry_request("golem", invoke(1).operation);
    assert_eq!(request.caller, caller());
    assert!(request.principal.same_record(&caller().immediate));
}

#[test]
async fn todays_error_is_the_error_of_the_first_refused_check() {
    let auth = user(&["agent(acme/shop/prod/cart/*) @ acme : invoke : increment"]);
    let refused = check(1, AgentVerb::Invoke, method("decrement"));
    let authorizer = CompatibilityAuthorizer::new(&auth, vec![vec![refused.clone()].into()]);
    let request = invoke(1);
    assert!(matches!(
        authorizer.decide(&request).await,
        Decision::Deny(_)
    ));
    assert_eq!(
        authorizer.todays_error(&request).to_string(),
        auth.authorize_permission(&refused).unwrap_err().to_string()
    );
}

#[test]
async fn todays_error_names_a_check_that_does_not_belong_to_its_part() {
    let auth = user(&["agent(acme/shop/prod/cart/*) @ acme : * : *"]);
    let delete = check(1, AgentVerb::Delete, AgentResourcePattern::Empty);
    let authorizer = CompatibilityAuthorizer::new(&auth, vec![vec![delete.clone()].into()]);
    assert_eq!(
        authorizer.todays_error(&invoke(1)).to_string(),
        AuthorizationError::PermissionNotAllowed(Box::new(delete)).to_string()
    );
}

/// `account.permission-share(<owner>) : <verb> : team-access`, as today's share calls check it.
fn share_check(
    owner: &str,
    verb: golem_common::model::card::AccountPermissionShareVerb,
) -> PermissionTarget {
    PermissionTarget::AccountPermissionShare(ClassPermissionTarget {
        verb: Some(verb),
        owner: golem_common::model::card::owner::AccountOwnerPattern::Account {
            account: golem_common::model::account::AccountEmail::new(owner.to_string()),
        },
        resource: golem_common::model::card::AccountPermissionShareResourcePattern::Name(
            golem_common::model::permission_share::PermissionShareName("team-access".to_string()),
        ),
    })
}

fn share_view(owner: &str) -> PermissionTarget {
    share_check(
        owner,
        golem_common::model::card::AccountPermissionShareVerb::View,
    )
}

fn view_share() -> AuthorizationRequest {
    share_request(CatalogOperation::ViewPermissionShare)
}

fn share_request(operation: CatalogOperation) -> AuthorizationRequest {
    AuthorizationRequest::new(
        caller(),
        Operation::single(
            operation,
            Resource::Name("team-access".to_string()),
            Target::Account(golem_common::model::authority::AccountTarget {
                account_id: AccountId(Uuid::from_u128(1)),
            }),
        )
        .unwrap(),
    )
}

/// A share is visible to its owner or to its recipient: one decision, with today's two
/// alternatives in order. A caller that may see it as neither gets the error of the recipient's
/// check, which today's code tries last.
#[test]
async fn a_part_with_alternatives_is_allowed_by_either_and_refused_with_the_last_error() {
    let owner_view = "account.permission-share(owner) @ acme : view : team-access";
    let recipient_view = "account.permission-share(recipient) @ acme : view : team-access";
    let checks = || {
        vec![PartChecks::AnyChecks(vec![
            vec![share_view("owner")],
            vec![share_view("recipient")],
        ])]
    };
    for (grants, allowed) in [
        (vec![], false),
        (vec![owner_view], true),
        (vec![recipient_view], true),
        (vec![owner_view, recipient_view], true),
    ] {
        let auth = user(&grants);
        let authorizer = CompatibilityAuthorizer::new(&auth, checks());
        let decision = authorizer.decide(&view_share()).await;
        assert_eq!(
            matches!(decision, Decision::Allow(_)),
            allowed,
            "{grants:?}"
        );
        if !allowed {
            assert_eq!(
                format!("{:?}", authorizer.todays_error(&view_share())),
                format!(
                    "{:?}",
                    auth.authorize_permission(&share_view("recipient"))
                        .unwrap_err()
                )
            );
        }
    }

    // No alternative, or an empty one, allows nobody.
    let auth = user(&[owner_view, recipient_view]);
    for checks in [
        vec![PartChecks::AnyChecks(Vec::new())],
        vec![PartChecks::AnyChecks(vec![Vec::new()])],
    ] {
        let authorizer = CompatibilityAuthorizer::new(&auth, checks);
        assert!(matches!(
            authorizer.decide(&view_share()).await,
            Decision::Deny(_)
        ));
    }
}

/// A share's update is one part: its view by its owner or by its recipient, then its update by
/// its owner. A caller that may see the share but not update it gets the update's refusal,
/// whichever view it passes, as today; a caller that may see it as neither gets the refusal of
/// the recipient's view, which today's code tries last.
#[test]
async fn a_refused_part_with_alternatives_answers_with_the_list_that_passed_the_most_checks() {
    use golem_common::model::card::AccountPermissionShareVerb::Update;

    let owner_view = "account.permission-share(owner) @ acme : view : team-access";
    let recipient_view = "account.permission-share(recipient) @ acme : view : team-access";
    let update = "account.permission-share(owner) @ acme : update : team-access";
    let checks = || {
        vec![PartChecks::AnyChecks(vec![
            vec![share_view("owner"), share_check("owner", Update)],
            vec![share_view("recipient"), share_check("owner", Update)],
        ])]
    };
    let request = || share_request(CatalogOperation::UpdatePermissionShare);
    for (grants, refused) in [
        (vec![], Some(share_view("recipient"))),
        (vec![update], Some(share_view("recipient"))),
        (vec![owner_view], Some(share_check("owner", Update))),
        (vec![recipient_view], Some(share_check("owner", Update))),
        (
            vec![owner_view, recipient_view],
            Some(share_check("owner", Update)),
        ),
        (vec![owner_view, update], None),
        (vec![recipient_view, update], None),
    ] {
        let auth = user(&grants);
        let authorizer = CompatibilityAuthorizer::new(&auth, checks());
        let decision = authorizer.decide(&request()).await;
        assert_eq!(
            matches!(decision, Decision::Allow(_)),
            refused.is_none(),
            "{grants:?}"
        );
        if let Some(refused) = refused {
            assert_eq!(
                format!("{:?}", authorizer.todays_error(&request())),
                format!("{:?}", auth.authorize_permission(&refused).unwrap_err()),
                "{grants:?}"
            );
        }
    }
}

/// Keeps every audit record that it stores.
#[derive(Default)]
struct KeepingSink(std::sync::Mutex<Vec<audit::AuditRecord>>);

impl KeepingSink {
    fn records(&self) -> Vec<audit::AuditRecord> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl audit::AuditSink for KeepingSink {
    async fn record(&self, record: audit::AuditRecord) -> Result<(), audit::AuditSinkError> {
        self.0.lock().unwrap().push(record);
        Ok(())
    }
}

/// Fails every write.
struct FailingSink;

#[async_trait::async_trait]
impl audit::AuditSink for FailingSink {
    async fn record(&self, _record: audit::AuditRecord) -> Result<(), audit::AuditSinkError> {
        Err(audit::AuditSinkError::Unavailable("down".to_string()))
    }
}

const VIEWER: &str = "agent(acme/shop/prod/cart/*) @ acme : view :";

/// A caller that the API token `token` authenticated, with the cards of `grants`.
fn token_user(grants: &[&str], token: golem_common::model::auth::TokenId) -> AuthCtx {
    let AuthCtx::Agent(agent) = user(grants) else {
        unreachable!()
    };
    AuthCtx::User(UserAuthCtx {
        account_id: agent.account_id,
        account_email: agent.account_email,
        account_plan_id: golem_common::model::plan::PlanId(Uuid::from_u128(3)),
        account_roles: Default::default(),
        effective_surface: agent.effective_surface,
        delegation_surface: None,
        authenticated_by: Some(token),
    })
}

fn view_agent() -> Operation {
    Operation::single(
        CatalogOperation::ViewAgent,
        Resource::None,
        Target::Agent(agent(1)),
    )
    .unwrap()
}

fn view_checks() -> Vec<PartChecks> {
    vec![vec![check(1, AgentVerb::View, AgentResourcePattern::Empty)].into()]
}

fn decision_audit(
    sink: std::sync::Arc<dyn audit::AuditSink>,
    seconds: u64,
) -> audit::DecisionAudit {
    audit::DecisionAudit::new(sink, std::time::Duration::from_secs(seconds))
}

#[test]
async fn the_decide_step_records_an_allowed_management_read_with_its_surface_and_token() {
    let sink = std::sync::Arc::new(KeepingSink::default());
    let token = golem_common::model::auth::TokenId(Uuid::from_u128(0x70));

    decide_with_todays_checks(
        &token_user(&[VIEWER], token),
        AuthorizationRequest::new(caller(), view_agent()),
        view_checks(),
        &decision_audit(sink.clone(), 5),
        surface::Surface::Mcp,
    )
    .await
    .unwrap();

    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].surface, "mcp");
    assert_eq!(records[0].authenticated_by, Some(token));
    assert_eq!(records[0].outcome, audit::AuditOutcome::Allowed);
}

#[test]
async fn the_decide_step_refuses_an_allowed_management_read_whose_record_cannot_be_written() {
    let error = decide_with_todays_checks(
        &user(&[VIEWER]),
        AuthorizationRequest::new(caller(), view_agent()),
        view_checks(),
        &decision_audit(std::sync::Arc::new(FailingSink), 7),
        surface::Surface::Rest,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            &error,
            AuthorizationError::AuditUnavailable(unavailable)
                if unavailable.retry_after == std::time::Duration::from_secs(7)
        ),
        "{error:?}"
    );
}

#[test]
async fn the_decide_step_keeps_todays_error_for_a_denial_whose_record_cannot_be_written() {
    let auth = user(&[]);
    let refused = check(1, AgentVerb::View, AgentResourcePattern::Empty);

    let error = decide_with_todays_checks(
        &auth,
        AuthorizationRequest::new(caller(), view_agent()),
        vec![vec![refused.clone()].into()],
        &decision_audit(std::sync::Arc::new(FailingSink), 5),
        surface::Surface::Rest,
    )
    .await
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        auth.authorize_permission(&refused).unwrap_err().to_string()
    );
}

#[test]
async fn the_system_context_writes_no_record() {
    let sink = std::sync::Arc::new(KeepingSink::default());

    decide_with_todays_checks(
        &AuthCtx::System,
        AuthorizationRequest::new(caller(), view_agent()),
        vec![PartChecks::Checks(Vec::new())],
        &decision_audit(sink.clone(), 5),
        surface::Surface::Rest,
    )
    .await
    .unwrap();

    assert!(sink.records().is_empty());
}

/// A call site whose checks cannot decide its part has a defect: a caller that passes every
/// check is still refused. A debug build stops on it, so that a test of the call site fails.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "The checks of the call site cannot decide view-agent")]
async fn a_debug_build_stops_on_checks_that_cannot_decide_their_part() {
    let _ = decide_with_todays_checks(
        &user(&[VIEWER]),
        AuthorizationRequest::new(caller(), view_agent()),
        vec![PartChecks::Checks(Vec::new())],
        &decision_audit(std::sync::Arc::new(KeepingSink::default()), 5),
        surface::Surface::Rest,
    )
    .await;
}

#[derive(Debug)]
enum Answer {
    Hidden,
    Kept(AuthorizationError),
}

impl From<AuthorizationError> for Answer {
    fn from(error: AuthorizationError) -> Self {
        Self::Kept(error)
    }
}

#[test]
fn hide_denial_hides_a_denial_and_keeps_an_unavailable_audit_and_a_self_target_refusal() {
    let denial = AuthorizationError::SystemOnlyActionNotAllowed("delete".to_string());
    assert!(matches!(
        denial.hide_denial(|| Answer::Hidden),
        Answer::Hidden
    ));

    let unavailable = AuthorizationError::AuditUnavailable(audit::AuditUnavailable {
        retry_after: std::time::Duration::from_secs(5),
    });
    assert!(matches!(
        unavailable.hide_denial(|| Answer::Hidden),
        Answer::Kept(AuthorizationError::AuditUnavailable(_))
    ));

    assert!(matches!(
        AuthorizationError::SelfTarget.hide_denial(|| Answer::Hidden),
        Answer::Kept(AuthorizationError::SelfTarget)
    ));
}
