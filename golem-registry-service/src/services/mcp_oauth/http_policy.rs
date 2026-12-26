// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.

use super::McpOAuthError;
use crate::services::account_usage::AccountUsageService;
use crate::services::decision::{Decisions, environment_target_of, refused_check};
use crate::services::deployment::{authorize_environment_permission, environment_check};
use crate::services::domain_registration::environment_owner;
use crate::services::security_scheme::security_scheme_check;
use golem_common::model::account::AccountId;
use golem_common::model::authority::{CatalogOperation, Operation, OperationPart, Resource};
use golem_common::model::card::network_target::http_target;
use golem_common::model::card::{EnvironmentSecuritySchemeVerb, EnvironmentVerb};
use golem_common::model::environment::Environment;
use golem_common::model::security_scheme::SecuritySchemeName;
use golem_mcp_import::transport::TransportError;
use golem_mcp_import::transport::sender::HttpPolicy;
use golem_service_base::model::auth::AuthCtx;
use http::Uri;
use std::sync::Arc;

#[derive(Clone)]
pub struct McpHttpPolicy {
    runtime_auth: Option<AuthCtx>,
    owner: AccountId,
    usage: Arc<AccountUsageService>,
}

impl McpHttpPolicy {
    /// The trusted caller captures the effective surface at its live boundary.
    pub fn runtime(
        auth: AuthCtx,
        environment: &Environment,
        usage: Arc<AccountUsageService>,
    ) -> Result<Self, McpOAuthError> {
        if !matches!(auth, AuthCtx::Agent(_)) {
            return Err(TransportError::Denied.into());
        }
        if auth.access_account_id() != environment.owner_account_id {
            return Err(McpOAuthError::OwnerMismatch);
        }
        Ok(Self {
            owner: auth.access_account_id(),
            runtime_auth: Some(auth),
            usage,
        })
    }

    /// Consent is a scheme-administration operation, not an agent network call.
    /// Provider discovery still validates every URL independently of this policy.
    pub async fn operator(
        auth: &AuthCtx,
        environment: &Environment,
        scheme: &SecuritySchemeName,
        usage: Arc<AccountUsageService>,
        decisions: &Decisions,
    ) -> Result<Self, McpOAuthError> {
        decide_operator(auth, environment, scheme, decisions).await?;
        Ok(Self {
            runtime_auth: None,
            owner: environment.owner_account_id,
            usage,
        })
    }

    pub fn inspection(
        auth: &AuthCtx,
        environment: &Environment,
        usage: Arc<AccountUsageService>,
    ) -> Result<Self, McpOAuthError> {
        for verb in [EnvironmentVerb::View, EnvironmentVerb::ViewDeployment] {
            authorize_environment_permission(auth, environment, verb)
                .map_err(|_| McpOAuthError::ImportNotFound)?;
        }
        authorize_environment_permission(auth, environment, EnvironmentVerb::ViewTools)?;
        Ok(Self {
            runtime_auth: None,
            owner: environment.owner_account_id,
            usage,
        })
    }

    pub fn preview(
        auth: &AuthCtx,
        environment: &Environment,
        usage: Arc<AccountUsageService>,
    ) -> Result<Self, McpOAuthError> {
        authorize_environment_permission(auth, environment, EnvironmentVerb::View)
            .map_err(|_| McpOAuthError::ImportNotFound)?;
        authorize_environment_permission(auth, environment, EnvironmentVerb::Deploy)?;
        authorize_environment_permission(auth, environment, EnvironmentVerb::ViewTools)?;
        Ok(Self {
            runtime_auth: None,
            owner: environment.owner_account_id,
            usage,
        })
    }

    /// Check cached observations and coalesced fetch admission without charging
    /// another request. Only the fetch owner admits actual network attempts.
    pub fn authorize(&self, target: &Uri) -> Result<(), McpOAuthError> {
        let target = http_target(&target.to_string()).map_err(|_| TransportError::Denied)?;
        if let Some(auth) = &self.runtime_auth {
            auth.authorize_permission(&target.permission)
                .map_err(|_| TransportError::Denied)?;
        }
        Ok(())
    }
}

impl HttpPolicy for McpHttpPolicy {
    type Error = McpOAuthError;

    async fn admit(&mut self, target: &Uri) -> Result<(), Self::Error> {
        self.authorize(target)?;
        self.usage.record_http_call(self.owner).await?;
        Ok(())
    }
}

/// Decides the MCP OAuth administration of the security scheme `scheme` in `environment`, from
/// today's check of the scheme's update.
pub(super) async fn decide_operator(
    auth: &AuthCtx,
    environment: &Environment,
    scheme: &SecuritySchemeName,
    decisions: &Decisions,
) -> Result<(), McpOAuthError> {
    decisions
        .decide(
            auth,
            Operation::single(
                CatalogOperation::ManageMcpOauth,
                Resource::Name(scheme.0.clone()),
                environment_target_of(environment),
            ),
            security_scheme_check(
                environment_owner(environment),
                scheme,
                EnvironmentSecuritySchemeVerb::Update,
            ),
        )
        .await?;
    Ok(())
}

/// Decides inspecting an MCP import of the current deployment of `environment`: today's view,
/// deployment view and tool view checks, the first two hidden as "import not found".
pub(super) async fn decide_inspection(
    auth: &AuthCtx,
    environment: &Environment,
    decisions: &Decisions,
) -> Result<(), McpOAuthError> {
    decide_on_import(
        auth,
        environment,
        decisions,
        CatalogOperation::InspectMcpImport,
        [
            EnvironmentVerb::View,
            EnvironmentVerb::ViewDeployment,
            EnvironmentVerb::ViewTools,
        ],
        &[EnvironmentVerb::View, EnvironmentVerb::ViewDeployment],
    )
    .await
}

/// Decides previewing an MCP import before a deployment of `environment`: today's view, deploy
/// and tool view checks, the first hidden as "import not found".
pub(super) async fn decide_preview(
    auth: &AuthCtx,
    environment: &Environment,
    decisions: &Decisions,
) -> Result<(), McpOAuthError> {
    decide_on_import(
        auth,
        environment,
        decisions,
        CatalogOperation::PreviewMcpImport,
        [
            EnvironmentVerb::View,
            EnvironmentVerb::Deploy,
            EnvironmentVerb::ViewTools,
        ],
        &[EnvironmentVerb::View],
    )
    .await
}

/// Decides `operation` on the MCP imports of `environment` in one decision, whose part `i`
/// today's code checks with the environment check of `verbs[i]`. A refusal of the check of a verb
/// in `hidden` is "import not found", as today; every other error, an audit failure included,
/// keeps its own.
async fn decide_on_import(
    auth: &AuthCtx,
    environment: &Environment,
    decisions: &Decisions,
    operation: CatalogOperation,
    verbs: [EnvironmentVerb; 3],
    hidden: &[EnvironmentVerb],
) -> Result<(), McpOAuthError> {
    let target = environment_target_of(environment);
    let parts = operation
        .parts()
        .iter()
        .map(|shape| OperationPart::new(shape.verb, Resource::None, target.clone()))
        .collect();
    let checks = verbs
        .iter()
        .map(|verb| vec![environment_check(environment, *verb)].into())
        .collect();
    decisions
        .decide_parts(auth, Operation::new(operation, parts), checks)
        .await
        .map_err(|error| {
            let hides = hidden
                .iter()
                .any(|verb| refused_check(&error) == Some(&environment_check(environment, *verb)));
            if hides {
                McpOAuthError::ImportNotFound
            } else {
                error.into()
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::decision::test_decisions;
    use golem_common::model::account::AccountEmail;
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{EffectiveSurface, parse_permission};
    use golem_common::model::environment::{EnvironmentId, EnvironmentName, EnvironmentRevision};
    use golem_service_base::model::auth::AuthorizationError;
    use test_r::test;

    /// Inspection and preview are each one decision with today's three environment checks, in
    /// today's order. Today a caller without the environment's view, or for an inspection without
    /// its deployment view, finds no import; a caller that lacks a later check gets that check's
    /// 403.
    #[test]
    async fn import_decisions_keep_todays_answers_for_each_missing_check() {
        let environment = Environment {
            id: EnvironmentId::new(),
            revision: EnvironmentRevision::INITIAL,
            application_id: ApplicationId::new(),
            application_name: ApplicationName::try_from("shop").unwrap(),
            name: EnvironmentName::try_from("dev").unwrap(),
            diff_model_version: 0,
            compatibility_check: false,
            tool_compatibility_mode: Default::default(),
            version_check: false,
            security_overrides: false,
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("acme"),
            current_deployment: None,
        };
        let decisions = test_decisions();
        let view = (EnvironmentVerb::View, "view");
        let view_deployment = (EnvironmentVerb::ViewDeployment, "view-deployment");
        let deploy = (EnvironmentVerb::Deploy, "deploy");
        let view_tools = (EnvironmentVerb::ViewTools, "view-tools");
        // Each operation, its checks in today's order, and the answer when only that check is
        // missing.
        for (operation, checks) in [
            (
                "inspection",
                [
                    (view, "not found"),
                    (view_deployment, "not found"),
                    (view_tools, "forbidden"),
                ],
            ),
            (
                "preview",
                [
                    (view, "not found"),
                    (deploy, "forbidden"),
                    (view_tools, "forbidden"),
                ],
            ),
        ] {
            for missing in 0..=checks.len() {
                let grants = checks
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != missing)
                    .map(|(_, ((_, name), _))| {
                        parse_permission(&format!("environment(acme/shop/dev) @ acme : {name} :"))
                            .unwrap()
                    })
                    .collect::<Vec<_>>();
                let surface = EffectiveSurface::from_grants(
                    &grants,
                    &[],
                    &[],
                    &[],
                    &RecipientPattern::parse("acme").unwrap(),
                )
                .unwrap();
                let auth = AuthCtx::agent_with_effective_surface(
                    AccountId::new(),
                    AccountEmail::new("acme"),
                    surface,
                );
                let result = match operation {
                    "inspection" => decide_inspection(&auth, &environment, &decisions).await,
                    _ => decide_preview(&auth, &environment, &decisions).await,
                };
                let expected = checks.get(missing).map_or("allowed", |(_, answer)| *answer);
                let answer = match result {
                    Ok(()) => "allowed",
                    Err(McpOAuthError::ImportNotFound) => "not found",
                    Err(McpOAuthError::Unauthorized(AuthorizationError::PermissionNotAllowed(
                        check,
                    ))) if *check == environment_check(&environment, checks[missing].0.0) => {
                        "forbidden"
                    }
                    Err(other) => panic!("{operation}, missing {missing}: {other:?}"),
                };
                assert_eq!(answer, expected, "{operation}, missing check {missing}");
            }
        }
    }
}
