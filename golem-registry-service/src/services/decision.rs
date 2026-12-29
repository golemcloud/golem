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

use crate::services::environment::environment_view_check;
use golem_common::model::authority::{
    AccountTarget, ApplicationTarget, CatalogOperation, ComponentTarget, EnvironmentTarget,
    Grantors, Operation, OperationShapeError, Resource, Target,
};
use golem_common::model::card::{PartChecks, PermissionTarget};
use golem_common::model::component::ComponentName;
use golem_common::model::environment::Environment;
use golem_common::model::golem_issuer::GolemIssuer;
use golem_service_base::model::auth::audit::DecisionAudit;
use golem_service_base::model::auth::surface::Surface;
use golem_service_base::model::auth::{
    AuthCtx, AuthorizationError, any_alternative, decide_with_todays_checks,
};
use tracing::error;

/// Decides the registry's operations that the decision catalog names, from the card check that
/// each call site makes today, so that the move to `decide` changes no answer. Each decision is
/// audited; the registry decides only for its REST API.
#[derive(Clone, Debug)]
pub struct Decisions {
    golem_issuer: GolemIssuer,
    audit: DecisionAudit,
}

impl Decisions {
    pub fn new(golem_issuer: GolemIssuer, audit: DecisionAudit) -> Self {
        Self {
            golem_issuer,
            audit,
        }
    }

    /// Decides `operation`, whose parts today's code does not check as such: a listing whose
    /// gate the caller has already passed, and whose rows have their own checks. It refuses
    /// nobody, and it writes the operation's record; a record that cannot be written fails it.
    pub async fn decide_not_checked_today(
        &self,
        auth: &AuthCtx,
        operation: Result<Operation, OperationShapeError>,
    ) -> Result<Grantors, AuthorizationError> {
        match operation {
            Ok(operation) => {
                let checks = operation
                    .parts()
                    .iter()
                    .map(|_| PartChecks::NotCheckedToday)
                    .collect();
                let request = auth.entry_request(self.golem_issuer.to_string(), operation);
                decide_with_todays_checks(auth, request, checks, &self.audit, Surface::Rest).await
            }
            Err(shape) => {
                refused_shape(&shape);
                Ok(Grantors::default())
            }
        }
    }

    /// These decisions, for the rows of a listing that hands out each row's data: a row that the
    /// caller may not see writes no record and counts in no metric (see [`DecisionAudit::rows`]).
    pub fn rows(&self) -> Self {
        Self {
            golem_issuer: self.golem_issuer.clone(),
            audit: self.audit.rows(),
        }
    }

    /// These decisions, for an operation on one target that exists only when `found`. A
    /// decision on a missing target records a refusal, but no allowed read: an allowed caller
    /// learns only that the target is missing (see [`DecisionAudit::denials_only`]).
    pub fn for_target(&self, found: bool) -> Self {
        Self {
            golem_issuer: self.golem_issuer.clone(),
            audit: if found {
                self.audit.clone()
            } else {
                self.audit.denials_only()
            },
        }
    }

    /// Decides `operation` for the caller of `auth` from today's `check`. A denial is the error
    /// that today's check gives. An operation that the catalog refuses is a defect of its call
    /// site: a debug build stops on it, and a release build logs it and lets today's check answer,
    /// without an audit record.
    pub async fn decide(
        &self,
        auth: &AuthCtx,
        operation: Result<Operation, OperationShapeError>,
        check: PermissionTarget,
    ) -> Result<Grantors, AuthorizationError> {
        self.decide_checks(auth, operation, vec![check]).await
    }

    /// Decides `operation`, whose one part today's code checks with each of `checks` in turn. A
    /// denial is the error of the first check that refuses, as today.
    pub async fn decide_checks(
        &self,
        auth: &AuthCtx,
        operation: Result<Operation, OperationShapeError>,
        checks: Vec<PermissionTarget>,
    ) -> Result<Grantors, AuthorizationError> {
        self.decide_parts(auth, operation, vec![checks.into()])
            .await
    }

    /// Decides `operation` with `resource` on `environment`, whose one part today's code checks
    /// with the environment's view check, then with each of `checks`. A refusal of the view check
    /// is `not_found`, as today's read of the environment answers; every other error, an audit
    /// failure included, keeps its own.
    pub async fn decide_in_environment<E: From<AuthorizationError>>(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        resource: Resource,
        environment: &Environment,
        checks: Vec<PermissionTarget>,
        not_found: impl FnOnce() -> E,
    ) -> Result<Grantors, E> {
        let view = environment_view_check(environment);
        self.decide_checks(
            auth,
            Operation::single(operation, resource, environment_target_of(environment)),
            std::iter::once(view.clone()).chain(checks).collect(),
        )
        .await
        .map_err(|error| hide_refusal(error, &view, not_found))
    }

    /// Decides one row of a listing as a row (see [`Self::rows`]): whether the caller may see
    /// it. A row whose audit record cannot be written fails the listing; a row that the caller
    /// may not see is left out, and writes no record.
    pub async fn decide_row(
        &self,
        auth: &AuthCtx,
        row: Result<Operation, OperationShapeError>,
        check: PermissionTarget,
    ) -> Result<bool, AuthorizationError> {
        match self.rows().decide(auth, row, check).await {
            Ok(_) => Ok(true),
            Err(error @ AuthorizationError::AuditUnavailable(_)) => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// Decides `operation`, whose part `i` today's code checks with `checks[i]`, in one decision
    /// with one audit record. A denial is the error that today's checks give, in the order of the
    /// parts. An operation that the catalog refuses is a defect of its call site: a debug build
    /// stops on it, and a release build logs it and lets today's checks answer, without an audit
    /// record.
    pub async fn decide_parts(
        &self,
        auth: &AuthCtx,
        operation: Result<Operation, OperationShapeError>,
        checks: Vec<PartChecks>,
    ) -> Result<Grantors, AuthorizationError> {
        match operation {
            Ok(operation) => {
                let request = auth.entry_request(self.golem_issuer.to_string(), operation);
                decide_with_todays_checks(auth, request, checks, &self.audit, Surface::Rest).await
            }
            Err(shape) => {
                refused_shape(&shape);
                for part in &checks {
                    todays_answer(auth, part)?;
                }
                Ok(Grantors::default())
            }
        }
    }
}

/// Reports an operation that the catalog refuses, which is a defect of its call site. A debug
/// build stops on it, so that a test of the call site fails; a release build logs it.
fn refused_shape(shape: &OperationShapeError) {
    if cfg!(debug_assertions) {
        panic!("Registry operation has no valid decision request: {shape}");
    }
    error!("Registry operation has no valid decision request: {shape}");
}

/// Today's answer for one part, from its checks alone.
fn todays_answer(auth: &AuthCtx, checks: &PartChecks) -> Result<(), AuthorizationError> {
    match checks {
        PartChecks::Checks(checks) => checks
            .iter()
            .try_for_each(|check| auth.authorize_permission(check)),
        PartChecks::NotCheckedToday => Ok(()),
        PartChecks::AnyChecks(alternatives) => {
            any_alternative(alternatives, |check| auth.authorize_permission(check)).map_err(
                |error| {
                    error.unwrap_or_else(|| {
                        AuthorizationError::SystemOnlyActionNotAllowed(
                            "an operation part without an alternative".to_string(),
                        )
                    })
                },
            )
        }
    }
}

/// The check whose refusal `error` is, if it is one. Call sites compare it with today's view
/// check that hides a resource, so that a decision that refuses on that check answers "not
/// found" as today, and every other refusal keeps its error.
pub fn refused_check(error: &AuthorizationError) -> Option<&PermissionTarget> {
    match error {
        AuthorizationError::PermissionNotAllowed(check)
        | AuthorizationError::PermissionEvaluationFailed { target: check, .. } => Some(check),
        _ => None,
    }
}

pub fn account_target(account_id: golem_common::model::account::AccountId) -> Target {
    Target::Account(AccountTarget { account_id })
}

pub fn application_target(
    account_id: golem_common::model::account::AccountId,
    application_id: golem_common::model::application::ApplicationId,
) -> Target {
    Target::Application(ApplicationTarget {
        account_id,
        application_id,
    })
}

pub fn environment_target(
    account_id: golem_common::model::account::AccountId,
    application_id: golem_common::model::application::ApplicationId,
    environment_id: golem_common::model::environment::EnvironmentId,
) -> Target {
    Target::Environment(EnvironmentTarget {
        account_id,
        application_id,
        environment_id,
    })
}

/// A refused decision as the caller's error: a refusal of `hidden`, today's view check that
/// hides a resource, is `not_found`, and every other error, an audit failure included, keeps its
/// own.
pub fn hide_refusal<E: From<AuthorizationError>>(
    error: AuthorizationError,
    hidden: &PermissionTarget,
    not_found: impl FnOnce() -> E,
) -> E {
    if refused_check(&error) == Some(hidden) {
        not_found()
    } else {
        error.into()
    }
}

/// The environment as the target of a part.
pub fn environment_target_of(environment: &Environment) -> Target {
    environment_target(
        environment.owner_account_id,
        environment.application_id,
        environment.id,
    )
}

fn environment_of(environment: &Environment) -> EnvironmentTarget {
    EnvironmentTarget {
        account_id: environment.owner_account_id,
        application_id: environment.application_id,
        environment_id: environment.id,
    }
}

/// The component `component_name` of `environment`, as the target of a part.
pub fn component_target(environment: &Environment, component_name: &ComponentName) -> Target {
    Target::Component(ComponentTarget {
        environment: environment_of(environment),
        component_name: component_name.clone(),
    })
}

/// An audit sink that stores nothing and never fails, for unit tests of decisions.
#[cfg(test)]
struct KeepsNoRecord;

#[cfg(test)]
#[async_trait::async_trait]
impl golem_service_base::model::auth::audit::AuditSink for KeepsNoRecord {
    async fn record(
        &self,
        _record: golem_service_base::model::auth::audit::AuditRecord,
    ) -> Result<(), golem_service_base::model::auth::audit::AuditSinkError> {
        Ok(())
    }
}

/// Decisions whose records go nowhere, for unit tests whose subject is the answer.
#[cfg(test)]
pub(crate) fn test_decisions() -> Decisions {
    Decisions::new(
        "https://golem.test".parse().unwrap(),
        DecisionAudit::new(
            std::sync::Arc::new(KeepsNoRecord),
            std::time::Duration::from_secs(5),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        account_target, application_target, component_target, environment_of, environment_target,
        environment_target_of,
    };
    use crate::services::{
        account, account_usage, agent_secret, application, card, component, deployment,
        domain_registration, environment, http_api_deployment, mcp_deployment, permission_share,
        reports, resource_definition, retry_policy, security_scheme, token,
    };
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::agent_secret::CanonicalAgentSecretPath;
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::auth::TokenId;
    use golem_common::model::authority::{
        CatalogOperation, HttpApiDeploymentTarget, McpDeploymentTarget, Operation, OperationPart,
        OperationShapeError, Resource, ResourceDefinitionTarget, ResourceKind, Target, TargetKind,
    };
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::card::{
        AccountTokenResourcePattern, AccountTokenVerb, AccountVerb, ApplicationVerb, CardId,
        CardVerb, EnvironmentAgentSecretVerb, EnvironmentDomainRegistrationVerb, EnvironmentVerb,
        PermissionTarget, SystemVerb, check_belongs_to_part,
    };
    use golem_common::model::component::ComponentName;
    use golem_common::model::domain_registration::Domain;
    use golem_common::model::environment::{
        Environment, EnvironmentId, EnvironmentName, EnvironmentRevision,
    };
    use golem_common::model::http_api_deployment::HttpApiDeploymentId;
    use golem_common::model::mcp_deployment::McpDeploymentId;
    use golem_common::model::quota::ResourceDefinitionId;
    use test_r::test;

    fn test_environment() -> Environment {
        Environment {
            id: EnvironmentId::new(),
            revision: EnvironmentRevision::INITIAL,
            application_id: ApplicationId::new(),
            application_name: ApplicationName::try_from("app").unwrap(),
            name: EnvironmentName::try_from("dev").unwrap(),
            diff_model_version: 0,
            compatibility_check: false,
            tool_compatibility_mode: Default::default(),
            version_check: false,
            security_overrides: false,
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("owner@example.com"),
            current_deployment: None,
        }
    }

    /// Each operation that a call site of the registry decides, with the check that the call site
    /// passes for it today. A call site that decides a new operation adds its pair here.
    fn call_site_pairs() -> Vec<(
        &'static str,
        Result<Operation, OperationShapeError>,
        PermissionTarget,
    )> {
        let environment = test_environment();
        let email = environment.owner_account_email.clone();
        let account = account_target(environment.owner_account_id);
        let application =
            application_target(environment.owner_account_id, environment.application_id);
        let environment_of = || {
            environment_target(
                environment.owner_account_id,
                environment.application_id,
                environment.id,
            )
        };
        let owner = EnvironmentOwnerPattern::Environment {
            account: email.clone(),
            application: environment.application_name.clone(),
            environment: environment.name.clone(),
        };
        let token_id = TokenId::new();
        let card_id = CardId::new();
        let single = Operation::single;

        let mut pairs = vec![
            (
                "update an account",
                single(
                    CatalogOperation::UpdateAccount,
                    Resource::None,
                    account.clone(),
                ),
                account::account_permission_target(&email, AccountVerb::Update),
            ),
            (
                "create an account",
                single(
                    CatalogOperation::CreateAccount,
                    Resource::None,
                    account.clone(),
                ),
                account::system_permission_target(SystemVerb::CreateAccount),
            ),
            (
                "create an application",
                single(
                    CatalogOperation::CreateApplication,
                    Resource::None,
                    account.clone(),
                ),
                application::application_permission_target(
                    &email,
                    &environment.application_name,
                    ApplicationVerb::Create,
                ),
            ),
            (
                "create an environment",
                single(
                    CatalogOperation::CreateEnvironment,
                    Resource::None,
                    application,
                ),
                environment::environment_permission_target(
                    &email,
                    &environment.application_name,
                    &environment.name,
                    EnvironmentVerb::Create,
                ),
            ),
            (
                "deploy an environment",
                single(
                    CatalogOperation::DeployEnvironment,
                    Resource::None,
                    environment_of(),
                ),
                deployment::environment_check(&environment, EnvironmentVerb::Deploy),
            ),
            (
                "register a host",
                single(
                    CatalogOperation::RegisterHost,
                    Resource::Name("api.example.com".to_string()),
                    environment_of(),
                ),
                domain_registration::domain_registration_check(
                    owner.clone(),
                    Some(&Domain("api.example.com".to_string())),
                    EnvironmentDomainRegistrationVerb::Create,
                ),
            ),
            (
                "view an API token, list the API tokens",
                single(
                    CatalogOperation::ViewApiToken,
                    Resource::ApiToken(token_id),
                    account.clone(),
                ),
                token::account_token_permission_target(
                    &email,
                    AccountTokenVerb::View,
                    AccountTokenResourcePattern::Token(token_id),
                ),
            ),
            (
                "create an API token",
                single(
                    CatalogOperation::CreateApiTokens,
                    Resource::None,
                    account.clone(),
                ),
                token::account_token_permission_target(
                    &email,
                    AccountTokenVerb::Create,
                    AccountTokenResourcePattern::Any,
                ),
            ),
            (
                "revoke an API token, its view check",
                single(
                    CatalogOperation::RevokeApiToken,
                    Resource::ApiToken(token_id),
                    account.clone(),
                ),
                token::account_token_permission_target(
                    &email,
                    AccountTokenVerb::View,
                    AccountTokenResourcePattern::Token(token_id),
                ),
            ),
            (
                "revoke an API token, its delete check",
                single(
                    CatalogOperation::RevokeApiToken,
                    Resource::ApiToken(token_id),
                    account.clone(),
                ),
                token::account_token_permission_target(
                    &email,
                    AccountTokenVerb::Delete,
                    AccountTokenResourcePattern::Token(token_id),
                ),
            ),
            (
                "get a card",
                single(
                    CatalogOperation::InspectCard,
                    Resource::Card(card_id),
                    account.clone(),
                ),
                card::card_check(&email, CardVerb::Inspect),
            ),
            (
                "list the cards of an account",
                single(
                    CatalogOperation::ListAccountCards,
                    Resource::All,
                    account.clone(),
                ),
                card::card_check(&email, CardVerb::Inspect),
            ),
            (
                "revoke a card",
                single(
                    CatalogOperation::RevokeCard,
                    Resource::Card(card_id),
                    account.clone(),
                ),
                card::card_check(&email, CardVerb::Revoke),
            ),
            (
                "view the account summaries report",
                single(
                    CatalogOperation::ViewAccountSummariesReport,
                    Resource::None,
                    account.clone(),
                ),
                reports::system_permission_target(SystemVerb::ViewAccountSummariesReport),
            ),
            (
                "view the account counts report",
                single(
                    CatalogOperation::ViewAccountCountsReport,
                    Resource::None,
                    account,
                ),
                reports::system_permission_target(SystemVerb::ViewAccountCountsReport),
            ),
        ];

        // The secret call sites pass these verbs; each one decides the operation of its verb.
        let key = CanonicalAgentSecretPath(vec!["db".to_string(), "password".to_string()]);
        for (site, verb) in [
            ("create a secret", EnvironmentAgentSecretVerb::Create),
            ("update a secret", EnvironmentAgentSecretVerb::Update),
            ("delete a secret", EnvironmentAgentSecretVerb::Delete),
            (
                "get a secret, list the secrets",
                EnvironmentAgentSecretVerb::View,
            ),
        ] {
            pairs.push((
                site,
                single(
                    agent_secret::secret_operation(verb),
                    Resource::Path(key.0.join("/")),
                    environment_of(),
                ),
                agent_secret::agent_secret_check(owner.clone(), &key, verb),
            ));
        }

        for (site, name, checks) in management_call_sites(&environment) {
            for check in checks {
                pairs.push((site, sample_operation(name, &environment), check));
            }
        }
        pairs
    }

    /// An operation of `name` with one sample target and resource of the kinds that the catalog
    /// gives each of its parts.
    fn sample_operation(
        name: CatalogOperation,
        environment: &Environment,
    ) -> Result<Operation, OperationShapeError> {
        let parts = name
            .parts()
            .iter()
            .map(|shape| {
                let resource = match shape.resource {
                    ResourceKind::None => Resource::None,
                    ResourceKind::All => Resource::All,
                    ResourceKind::Name => Resource::Name("sample".to_string()),
                    ResourceKind::Revision => Resource::Revision(1),
                    other => panic!("{}: no sample resource of kind {other:?}", name.name()),
                };
                let target = match shape.targets[0] {
                    TargetKind::Account => account_target(environment.owner_account_id),
                    TargetKind::Application => {
                        application_target(environment.owner_account_id, environment.application_id)
                    }
                    TargetKind::Environment => environment_target_of(environment),
                    TargetKind::Component => {
                        component_target(environment, &ComponentName("shop".to_string()))
                    }
                    TargetKind::HttpApiDeployment => {
                        Target::HttpApiDeployment(HttpApiDeploymentTarget {
                            environment: environment_of(environment),
                            http_api_deployment_id: HttpApiDeploymentId::new(),
                            domain: Domain("api.shop.test".to_string()),
                        })
                    }
                    TargetKind::McpDeployment => Target::McpDeployment(McpDeploymentTarget {
                        environment: environment_of(environment),
                        mcp_deployment_id: McpDeploymentId::new(),
                        domain: Domain("mcp.shop.test".to_string()),
                    }),
                    TargetKind::ResourceDefinition => {
                        Target::ResourceDefinition(ResourceDefinitionTarget {
                            environment: environment_of(environment),
                            resource_definition_id: ResourceDefinitionId::new(),
                            resource_name: golem_common::model::quota::ResourceName(
                                "requests".to_string(),
                            ),
                        })
                    }
                    other => panic!("{}: no sample target of kind {other:?}", name.name()),
                };
                OperationPart::new(shape.verb, resource, target)
            })
            .collect();
        Operation::new(name, parts)
    }

    /// Each management operation of one part that a call site of the registry decides, with
    /// every check that the call site passes for it today, scope view checks included. A call
    /// site that decides a new management operation adds it here.
    fn management_call_sites(
        environment: &Environment,
    ) -> Vec<(&'static str, CatalogOperation, Vec<PermissionTarget>)> {
        use CatalogOperation as Op;
        use golem_common::model::card::{
            AccountPermissionShareResourcePattern as ShareResource,
            AccountPermissionShareVerb as Share, AccountUsageVerb as Usage,
            ComponentResourcePattern, ComponentVerb, EnvironmentHttpApiDeploymentVerb as Http,
            EnvironmentMcpDeploymentVerb as Mcp, EnvironmentResourceDefinitionVerb as Quota,
            EnvironmentRetryPolicyVerb as Retry, EnvironmentSecuritySchemeVerb as Scheme,
        };
        use golem_common::model::permission_share::PermissionShareName;
        use golem_common::model::quota::ResourceName;
        use golem_common::model::security_scheme::SecuritySchemeName;

        let email = &environment.owner_account_email;
        let owner = || EnvironmentOwnerPattern::Environment {
            account: email.clone(),
            application: environment.application_name.clone(),
            environment: environment.name.clone(),
        };
        let account = |verb| account::account_permission_target(email, verb);
        let usage = |verb| account_usage::account_usage_permission_target(email, verb);
        let application = |verb| {
            application::application_permission_target(email, &environment.application_name, verb)
        };
        let env = |verb| deployment::environment_check(environment, verb);
        let shop = ComponentName("shop".to_string());
        let component = |verb| {
            component::component_check(environment, &shop, verb, ComponentResourcePattern::Any)
        };
        let domain = Domain("api.example.com".to_string());
        let registration =
            |verb| domain_registration::domain_registration_check(owner(), Some(&domain), verb);
        let http =
            |verb| http_api_deployment::http_api_deployment_check(owner(), Some(&domain), verb);
        let mcp = |verb| mcp_deployment::mcp_deployment_check(owner(), Some(&domain), verb);
        let share = |verb| {
            permission_share::share_check(
                email,
                verb,
                ShareResource::Name(PermissionShareName("team".to_string())),
            )
        };
        let quota_name = ResourceName("cpu".to_string());
        let quota =
            |verb| resource_definition::resource_definition_check(owner(), Some(&quota_name), verb);
        let retry = |verb| retry_policy::retry_policy_check(owner(), Some("backoff"), verb);
        let scheme_name = SecuritySchemeName("oauth".to_string());
        let scheme = |verb| security_scheme::security_scheme_check(owner(), &scheme_name, verb);
        let env_view = env(EnvironmentVerb::View);

        vec![
            (
                "get an account",
                Op::ViewAccount,
                vec![account(AccountVerb::View)],
            ),
            (
                "list the deletion holds of an account",
                Op::ListAccountDeletionHolds,
                vec![account(AccountVerb::View)],
            ),
            (
                "delete an account",
                Op::DeleteAccount,
                vec![account(AccountVerb::View), account(AccountVerb::Delete)],
            ),
            (
                "set an account's plan",
                Op::SetAccountPlan,
                vec![account(AccountVerb::View), account(AccountVerb::SetPlan)],
            ),
            (
                "get an account's plan",
                Op::ViewAccountPlan,
                vec![account(AccountVerb::View), account(AccountVerb::ViewPlan)],
            ),
            (
                "get an account's usage",
                Op::ViewAccountUsage,
                vec![account(AccountVerb::View), usage(Usage::View)],
            ),
            (
                "set the monthly usage mode",
                Op::UpdateAccountUsage,
                vec![account(AccountVerb::View), usage(Usage::Update)],
            ),
            (
                "get a storage override",
                Op::ViewStorageOverride,
                vec![account(AccountVerb::View), usage(Usage::View)],
            ),
            (
                "set a storage override",
                Op::SetStorageOverride,
                vec![account(AccountVerb::View), usage(Usage::Update)],
            ),
            (
                "clear a storage override",
                Op::ClearStorageOverride,
                vec![
                    account(AccountVerb::View),
                    usage(Usage::Update),
                    account(AccountVerb::ViewPlan),
                ],
            ),
            (
                "get a memory override",
                Op::ViewMemoryOverride,
                vec![account(AccountVerb::View), usage(Usage::View)],
            ),
            (
                "set a memory override",
                Op::SetMemoryOverride,
                vec![account(AccountVerb::View), usage(Usage::Update)],
            ),
            (
                "clear a memory override",
                Op::ClearMemoryOverride,
                vec![
                    account(AccountVerb::View),
                    usage(Usage::Update),
                    account(AccountVerb::ViewPlan),
                ],
            ),
            (
                "create an application",
                Op::CreateApplication,
                vec![
                    account(AccountVerb::View),
                    application(ApplicationVerb::Create),
                ],
            ),
            (
                "get an application",
                Op::ViewApplication,
                vec![
                    account(AccountVerb::View),
                    application(ApplicationVerb::View),
                ],
            ),
            (
                "update an application",
                Op::UpdateApplication,
                vec![
                    application(ApplicationVerb::View),
                    application(ApplicationVerb::Update),
                ],
            ),
            (
                "delete an application",
                Op::DeleteApplication,
                vec![
                    application(ApplicationVerb::View),
                    application(ApplicationVerb::Delete),
                ],
            ),
            (
                "list the applications",
                Op::ListApplications,
                vec![account(AccountVerb::View)],
            ),
            (
                "create an environment",
                Op::CreateEnvironment,
                vec![
                    application(ApplicationVerb::View),
                    environment::environment_permission_target(
                        email,
                        &environment.application_name,
                        &environment.name,
                        EnvironmentVerb::Create,
                    ),
                ],
            ),
            (
                "get an environment",
                Op::ViewEnvironment,
                vec![application(ApplicationVerb::View), env_view.clone()],
            ),
            (
                "update an environment",
                Op::UpdateEnvironment,
                vec![env_view.clone(), env(EnvironmentVerb::Update)],
            ),
            (
                "delete an environment",
                Op::DeleteEnvironment,
                vec![env_view.clone(), env(EnvironmentVerb::Delete)],
            ),
            (
                "list the environments",
                Op::ListEnvironments,
                vec![application(ApplicationVerb::View)],
            ),
            (
                "roll back an environment",
                Op::RollbackEnvironment,
                vec![env_view.clone(), env(EnvironmentVerb::Deploy)],
            ),
            (
                "list the deployments",
                Op::ListEnvironmentDeployments,
                vec![env_view.clone(), env(EnvironmentVerb::ViewDeployment)],
            ),
            (
                "get a deployment",
                Op::ViewEnvironmentDeployment,
                vec![env_view.clone(), env(EnvironmentVerb::ViewDeployment)],
            ),
            (
                "get a deployment plan",
                Op::ViewEnvironmentDeploymentPlan,
                vec![env_view.clone(), env(EnvironmentVerb::ViewDeploymentPlan)],
            ),
            (
                "get a deployment summary",
                Op::ViewDeploymentSummary,
                vec![env_view.clone(), env(EnvironmentVerb::ViewDeploymentPlan)],
            ),
            (
                "get a deployed agent type",
                Op::ViewDeployedAgentType,
                vec![
                    env_view.clone(),
                    env(EnvironmentVerb::ViewDeployment),
                    env(EnvironmentVerb::ViewAgentTypes),
                ],
            ),
            (
                "list the deployed agent types",
                Op::ListDeployedAgentTypes,
                vec![
                    env_view.clone(),
                    env(EnvironmentVerb::ViewDeployment),
                    env(EnvironmentVerb::ViewAgentTypes),
                ],
            ),
            (
                "get a deployed tool",
                Op::ViewDeployedTool,
                vec![
                    env_view.clone(),
                    env(EnvironmentVerb::ViewDeployment),
                    env(EnvironmentVerb::ViewTools),
                ],
            ),
            (
                "list the deployed tools",
                Op::ListDeployedTools,
                vec![
                    env_view.clone(),
                    env(EnvironmentVerb::ViewDeployment),
                    env(EnvironmentVerb::ViewTools),
                ],
            ),
            (
                "list the deployed tool middlewares",
                Op::ListDeployedToolMiddlewares,
                vec![
                    env_view.clone(),
                    env(EnvironmentVerb::ViewDeployment),
                    env(EnvironmentVerb::ViewTools),
                ],
            ),
            (
                "get a component",
                Op::ViewComponent,
                vec![env_view.clone(), component(ComponentVerb::View)],
            ),
            (
                "get a component revision",
                Op::ViewComponentRevision,
                vec![env_view.clone(), component(ComponentVerb::View)],
            ),
            (
                "create a component",
                Op::CreateComponent,
                vec![env_view.clone(), component(ComponentVerb::Create)],
            ),
            (
                "update a component",
                Op::UpdateComponent,
                vec![
                    env_view.clone(),
                    component(ComponentVerb::View),
                    component(ComponentVerb::Update),
                ],
            ),
            (
                "delete a component",
                Op::DeleteComponent,
                vec![
                    env_view.clone(),
                    component(ComponentVerb::View),
                    component(ComponentVerb::Delete),
                ],
            ),
            (
                "list the components",
                Op::ListComponents,
                vec![env_view.clone(), component(ComponentVerb::View)],
            ),
            (
                "upload an initial agent file",
                Op::UploadInitialAgentFile,
                vec![env_view.clone(), env(EnvironmentVerb::Deploy)],
            ),
            (
                "get a host registration",
                Op::ViewHostRegistration,
                vec![
                    env_view.clone(),
                    registration(EnvironmentDomainRegistrationVerb::View),
                ],
            ),
            (
                "delete a host registration",
                Op::DeleteHostRegistration,
                vec![
                    registration(EnvironmentDomainRegistrationVerb::View),
                    registration(EnvironmentDomainRegistrationVerb::Delete),
                ],
            ),
            (
                "list the host registrations",
                Op::ListHostRegistrations,
                vec![
                    env_view.clone(),
                    registration(EnvironmentDomainRegistrationVerb::View),
                ],
            ),
            (
                "get an HTTP API deployment",
                Op::ViewHttpApiDeployment,
                vec![env_view.clone(), http(Http::View)],
            ),
            (
                "get an HTTP API deployment revision",
                Op::ViewHttpApiDeploymentRevision,
                vec![http(Http::View)],
            ),
            (
                "list the HTTP API deployments",
                Op::ListHttpApiDeployments,
                vec![env_view.clone()],
            ),
            (
                "create an HTTP API deployment",
                Op::CreateHttpApiDeployment,
                vec![
                    env_view.clone(),
                    http(Http::Create),
                    registration(EnvironmentDomainRegistrationVerb::View),
                ],
            ),
            (
                "update an HTTP API deployment",
                Op::UpdateHttpApiDeployment,
                vec![http(Http::View), http(Http::Update)],
            ),
            (
                "delete an HTTP API deployment",
                Op::DeleteHttpApiDeployment,
                vec![http(Http::View), http(Http::Delete)],
            ),
            (
                "get an MCP deployment",
                Op::ViewMcpDeployment,
                vec![env_view.clone(), mcp(Mcp::View)],
            ),
            (
                "get an MCP deployment revision",
                Op::ViewMcpDeploymentRevision,
                vec![mcp(Mcp::View)],
            ),
            (
                "list the MCP deployments",
                Op::ListMcpDeployments,
                vec![env_view.clone()],
            ),
            (
                "create an MCP deployment",
                Op::CreateMcpDeployment,
                vec![
                    env_view.clone(),
                    mcp(Mcp::Create),
                    registration(EnvironmentDomainRegistrationVerb::View),
                ],
            ),
            (
                "update an MCP deployment",
                Op::UpdateMcpDeployment,
                vec![mcp(Mcp::View), mcp(Mcp::Update)],
            ),
            (
                "delete an MCP deployment",
                Op::DeleteMcpDeployment,
                vec![mcp(Mcp::View), mcp(Mcp::Delete)],
            ),
            (
                "get a permission share",
                Op::ViewPermissionShare,
                vec![account(AccountVerb::View), share(Share::View)],
            ),
            (
                "create a permission share",
                Op::CreatePermissionShare,
                vec![account(AccountVerb::View), share(Share::Create)],
            ),
            (
                "update a permission share",
                Op::UpdatePermissionShare,
                vec![share(Share::View), share(Share::Update)],
            ),
            (
                "delete a permission share",
                Op::DeletePermissionShare,
                vec![share(Share::View), share(Share::Delete)],
            ),
            (
                "list the permission shares",
                Op::ListPermissionShares,
                vec![account(AccountVerb::View), share(Share::View)],
            ),
            (
                "get a resource definition",
                Op::ViewResourceDefinition,
                vec![env_view.clone(), quota(Quota::View)],
            ),
            (
                "get a resource definition revision",
                Op::ViewResourceDefinitionRevision,
                vec![quota(Quota::View)],
            ),
            (
                "list the resource definitions",
                Op::ListResourceDefinitions,
                vec![env_view.clone(), quota(Quota::View)],
            ),
            (
                "create a resource definition",
                Op::CreateResourceDefinition,
                vec![env_view.clone(), quota(Quota::Create)],
            ),
            (
                "update a resource definition",
                Op::UpdateResourceDefinition,
                vec![quota(Quota::View), quota(Quota::Update)],
            ),
            (
                "delete a resource definition",
                Op::DeleteResourceDefinition,
                vec![quota(Quota::View), quota(Quota::Delete)],
            ),
            (
                "get a retry policy",
                Op::ViewRetryPolicy,
                vec![retry(Retry::View)],
            ),
            (
                "list the retry policies",
                Op::ListRetryPolicies,
                vec![env_view.clone()],
            ),
            (
                "create a retry policy",
                Op::CreateRetryPolicy,
                vec![env_view.clone(), retry(Retry::Create)],
            ),
            (
                "update a retry policy",
                Op::UpdateRetryPolicy,
                vec![retry(Retry::View), retry(Retry::Update)],
            ),
            (
                "delete a retry policy",
                Op::DeleteRetryPolicy,
                vec![retry(Retry::View), retry(Retry::Delete)],
            ),
            (
                "get a security scheme",
                Op::ViewSecurityScheme,
                vec![scheme(Scheme::View)],
            ),
            (
                "list the security schemes",
                Op::ListSecuritySchemes,
                vec![env_view.clone()],
            ),
            (
                "create a security scheme",
                Op::CreateSecurityScheme,
                vec![env_view.clone(), scheme(Scheme::Create)],
            ),
            (
                "update a security scheme",
                Op::UpdateSecurityScheme,
                vec![scheme(Scheme::View), scheme(Scheme::Update)],
            ),
            (
                "delete a security scheme",
                Op::DeleteSecurityScheme,
                vec![scheme(Scheme::View), scheme(Scheme::Delete)],
            ),
            (
                "administer the MCP OAuth of a security scheme",
                Op::ManageMcpOauth,
                vec![scheme(Scheme::Update)],
            ),
        ]
    }

    /// The MCP import operations have one part for each of today's environment checks, in
    /// today's order.
    #[test]
    fn each_mcp_import_check_belongs_to_its_own_part() {
        let environment = test_environment();
        for (name, verbs) in [
            (
                CatalogOperation::InspectMcpImport,
                [
                    EnvironmentVerb::View,
                    EnvironmentVerb::ViewDeployment,
                    EnvironmentVerb::ViewTools,
                ],
            ),
            (
                CatalogOperation::PreviewMcpImport,
                [
                    EnvironmentVerb::View,
                    EnvironmentVerb::Deploy,
                    EnvironmentVerb::ViewTools,
                ],
            ),
        ] {
            let operation = sample_operation(name, &environment).unwrap();
            assert_eq!(operation.parts().len(), verbs.len(), "{}", name.name());
            for (index, (part, verb)) in operation.parts().iter().zip(verbs).enumerate() {
                let check = deployment::environment_check(&environment, verb);
                assert!(
                    check_belongs_to_part(name, part.verb, &check),
                    "{}: part {index} does not take today's {verb:?} check",
                    name.name()
                );
            }
        }
    }

    /// A check that is not a check of its part would deny every caller of its call site.
    #[test]
    fn every_call_site_check_belongs_to_its_part() {
        for (site, operation, check) in call_site_pairs() {
            let operation = operation.unwrap_or_else(|error| panic!("{site}: {error}"));
            for part in operation.parts() {
                assert!(
                    check_belongs_to_part(operation.name(), part.verb, &check),
                    "{site}: {check:?} is not a check of {:?}",
                    part.verb
                );
            }
        }
    }

    /// A revoke is one decision with today's two checks. A caller that may not see the token
    /// gets "token not found", as for an unknown token; one that may see it but not revoke it
    /// gets a 403; one that may do both is allowed. These are today's answers.
    #[test]
    async fn a_revoke_is_one_decision_with_todays_answers() {
        use crate::services::token::{TokenError, decide_revoke};
        use golem_common::model::card::recipient::RecipientPattern;
        use golem_common::model::card::{EffectiveSurface, parse_permission};
        use golem_service_base::model::auth::AuthCtx;

        let account_id = AccountId::new();
        let email = AccountEmail::new("acme");
        let token_id = TokenId::new();
        let decisions = super::test_decisions();
        let view = format!("account.token(acme) @ acme : view : {token_id}");
        let delete = format!("account.token(acme) @ acme : delete : {token_id}");
        let today = |auth: &AuthCtx| {
            let check = |verb| {
                token::account_token_permission_target(
                    &email,
                    verb,
                    AccountTokenResourcePattern::Token(token_id),
                )
            };
            if auth
                .authorize_permission(&check(AccountTokenVerb::View))
                .is_err()
            {
                "not found"
            } else if auth
                .authorize_permission(&check(AccountTokenVerb::Delete))
                .is_err()
            {
                "forbidden"
            } else {
                "allowed"
            }
        };
        for (grants, expected) in [
            (vec![], "not found"),
            (vec![view.clone()], "forbidden"),
            (vec![view.clone(), delete.clone()], "allowed"),
        ] {
            let grants = grants
                .iter()
                .map(|grant| parse_permission(grant).unwrap())
                .collect::<Vec<_>>();
            let surface = EffectiveSurface::from_grants(
                &grants,
                &[],
                &[],
                &[],
                &RecipientPattern::parse("acme").unwrap(),
            )
            .unwrap();
            let auth = AuthCtx::agent_with_effective_surface(account_id, email.clone(), surface);
            let answer = match decide_revoke(&decisions, &auth, account_id, &email, token_id).await
            {
                Ok(()) => "allowed",
                Err(TokenError::TokenNotFound(id)) if id == token_id => "not found",
                Err(TokenError::Unauthorized(_)) => "forbidden",
                Err(other) => panic!("{other}"),
            };
            assert_eq!(answer, expected, "{grants:?}");
            assert_eq!(answer, today(&auth), "{grants:?}");
        }
    }

    /// An operation that the catalog refuses is a defect of its call site. A debug build stops on
    /// it, so that a test of the call site fails.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "no valid decision request")]
    async fn a_debug_build_stops_on_an_operation_that_the_catalog_refuses() {
        use golem_service_base::model::auth::AuthCtx;

        let environment = test_environment();
        let operation = Operation::single(
            CatalogOperation::InspectMcpImport,
            Resource::None,
            environment_target_of(&environment),
        );
        assert!(operation.is_err());
        let _ = super::test_decisions()
            .decide_parts(&AuthCtx::System, operation, vec![])
            .await;
    }

    /// A row of a listing that the caller may not see writes no record, also when the listing
    /// passes decisions that are not its row decisions. A row that the caller may see writes one.
    #[test]
    async fn a_hidden_row_writes_no_record() {
        use golem_common::model::card::recipient::RecipientPattern;
        use golem_common::model::card::{EffectiveSurface, parse_permission};
        use golem_service_base::model::auth::AuthCtx;
        use golem_service_base::model::auth::audit::{
            AuditRecord, AuditSink, AuditSinkError, DecisionAudit,
        };
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Operations(Mutex<Vec<String>>);

        #[async_trait::async_trait]
        impl AuditSink for Operations {
            async fn record(&self, record: AuditRecord) -> Result<(), AuditSinkError> {
                self.0.lock().unwrap().push(record.operation.clone());
                Ok(())
            }
        }

        let environment = Environment {
            owner_account_email: AccountEmail::new("acme"),
            application_name: ApplicationName::try_from("shop").unwrap(),
            name: EnvironmentName::try_from("prod").unwrap(),
            ..test_environment()
        };
        let sink = Arc::new(Operations::default());
        let decisions = super::Decisions::new(
            "https://golem.test".parse().unwrap(),
            DecisionAudit::new(sink.clone(), std::time::Duration::from_secs(5)),
        );
        let caller = |grants: &[&str]| {
            let grants = grants
                .iter()
                .map(|grant| parse_permission(grant).unwrap())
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
                environment.owner_account_id,
                environment.owner_account_email.clone(),
                surface,
            )
        };
        let row = || {
            Operation::single(
                CatalogOperation::ListEnvironments,
                Resource::None,
                application_target(environment.owner_account_id, environment.application_id),
            )
            .and_then(|listing| listing.row(environment_target_of(&environment)))
        };
        let view = environment::environment_view_check(&environment);

        assert!(
            !decisions
                .decide_row(&caller(&[]), row(), view.clone())
                .await
                .unwrap()
        );
        assert_eq!(*sink.0.lock().unwrap(), Vec::<String>::new());

        assert!(
            decisions
                .decide_row(
                    &caller(&["environment(acme/shop/prod) @ acme : view : *"]),
                    row(),
                    view
                )
                .await
                .unwrap()
        );
        assert_eq!(
            *sink.0.lock().unwrap(),
            vec!["view-environment".to_string()]
        );
    }

    /// Every management call site passes checks that can decide its part: a caller that holds
    /// all of them is allowed. A call site whose checks the rule of the part refuses would refuse
    /// every caller, and its listing would hide every row.
    #[test]
    fn every_management_call_site_allows_a_caller_that_passes_its_checks() {
        use golem_common::model::card::recipient::RecipientPattern;
        use golem_common::model::card::{EffectiveSurface, checks_allow, parse_permission};

        let environment = Environment {
            owner_account_email: AccountEmail::new("acme"),
            application_name: ApplicationName::try_from("shop").unwrap(),
            name: EnvironmentName::try_from("prod").unwrap(),
            ..test_environment()
        };
        let grants = [
            "account(acme) @ acme : * :",
            "account.usage(acme) @ acme : * :",
            "account.permission-share(acme) @ acme : * : *",
            "application(acme/shop) @ acme : * :",
            "environment(acme/shop/prod) @ acme : * : *",
            "environment.domain-registration(acme/shop/prod) @ acme : * : *",
            "environment.http-api-deployment(acme/shop/prod) @ acme : * : *",
            "environment.mcp-deployment(acme/shop/prod) @ acme : * : *",
            "environment.resource-definition(acme/shop/prod) @ acme : * : *",
            "environment.retry-policy(acme/shop/prod) @ acme : * : *",
            "environment.security-scheme(acme/shop/prod) @ acme : * : *",
            "component(acme/shop/prod/shop) @ acme : * : *",
        ]
        .iter()
        .map(|grant| parse_permission(grant).unwrap())
        .collect::<Vec<_>>();
        let surface = EffectiveSurface::from_grants(
            &grants,
            &[],
            &[],
            &[],
            &RecipientPattern::parse("acme").unwrap(),
        )
        .unwrap();

        for (site, name, checks) in management_call_sites(&environment) {
            for check in &checks {
                assert!(surface.authorize(check).unwrap(), "{site}: {check:?}");
            }
            assert!(
                checks_allow(&surface, name, name.parts()[0].verb, &checks),
                "{site}: the rule of the part refuses {checks:?}"
            );
        }
    }
}
