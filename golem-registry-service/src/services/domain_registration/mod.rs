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

mod config;
mod errors;

use super::environment::{EnvironmentError, EnvironmentService};
use crate::repo::domain_registration::DomainRegistrationRepo;
use crate::repo::model::audit::ImmutableAuditFields;
use crate::repo::model::domain_registration::{
    DomainRegistrationAuthRecord, DomainRegistrationRecord, DomainRegistrationRepoError,
};
use crate::services::decision::{
    Decisions, environment_target, environment_target_of, hide_refusal,
};
use crate::services::environment::environment_view_check;
use crate::services::registry_change_notifier::{
    RegistryChangeNotifier, RequiresNotificationSignalExt,
};
pub use config::{
    AvailableDomainsConfig, DomainRegistrationConfig, RestrictedAvailableDomainsConfig,
};
pub use errors::DomainRegistrationError;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{CatalogOperation, Operation, Resource};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, DomainLabel, DomainNamePattern,
    EnvironmentDomainRegistrationResourcePattern, EnvironmentDomainRegistrationVerb,
    PermissionTarget,
};
use golem_common::model::domain_registration::{
    Domain, DomainRegistration, DomainRegistrationCreation, DomainRegistrationId,
};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_service_base::model::auth::AuthCtx;
use regex::Regex;
use std::collections::HashSet;
use std::sync::Arc;

pub struct DomainRegistrationService {
    domain_registration_repo: Arc<dyn DomainRegistrationRepo>,
    environment_service: Arc<EnvironmentService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    domain_matcher: DomainMatcher,
    reserved_domains: ReservedDomains,
    decisions: Decisions,
}

impl DomainRegistrationService {
    pub fn new(
        domain_registration_repo: Arc<dyn DomainRegistrationRepo>,
        environment_service: Arc<EnvironmentService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        config: DomainRegistrationConfig,
        decisions: Decisions,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            domain_registration_repo,
            environment_service,
            registry_change_notifier,
            domain_matcher: DomainMatcher::new(&config.available_domains)?,
            reserved_domains: ReservedDomains::new(&config.reserved_domains)?,
            decisions,
        })
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: DomainRegistrationCreation,
        auth: &AuthCtx,
    ) -> Result<DomainRegistration, DomainRegistrationError> {
        let environment = self.parent_environment(environment_id).await?;
        self.decisions
            .decide_in_environment(
                auth,
                CatalogOperation::RegisterHost,
                Resource::Name(data.domain.0.clone()),
                &environment,
                vec![domain_registration_check(
                    environment_owner(&environment),
                    Some(&data.domain),
                    EnvironmentDomainRegistrationVerb::Create,
                )],
                || DomainRegistrationError::ParentEnvironmentNotFound(environment_id),
            )
            .await?;

        let canonical = data
            .domain
            .canonical()
            .map_err(|_| DomainRegistrationError::InvalidDomain(data.domain.clone()))?;
        if canonical != data.domain {
            return Err(DomainRegistrationError::DomainNotCanonical {
                domain: data.domain,
                canonical,
            });
        }

        if !self
            .domain_matcher
            .domain_available_to_provision(&data.domain)
        {
            return Err(DomainRegistrationError::DomainCannotBeProvisioned(
                data.domain,
            ));
        }

        if self.reserved_domains.contains(&data.domain) {
            return Err(DomainRegistrationError::DomainReserved(data.domain));
        }

        let domain_registration = DomainRegistration {
            id: DomainRegistrationId::new(),
            environment_id,
            domain: data.domain.clone(),
        };

        let record = DomainRegistrationRecord::from_model(
            domain_registration,
            ImmutableAuditFields::new(auth.actor_account_id().0),
        );

        let created_record = self
            .domain_registration_repo
            .create(record)
            .await
            .map_err(|err| match err {
                DomainRegistrationRepoError::DomainAlreadyExists => {
                    DomainRegistrationError::DomainAlreadyExists(data.domain)
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier);

        let created: DomainRegistration = created_record.into();

        Ok(created)
    }

    pub async fn delete(
        &self,
        domain_registration_id: DomainRegistrationId,
        auth: &AuthCtx,
    ) -> Result<DomainRegistration, DomainRegistrationError> {
        self.decide_on_registration(
            domain_registration_id,
            auth,
            CatalogOperation::DeleteHostRegistration,
            Some(EnvironmentDomainRegistrationVerb::Delete),
        )
        .await?;

        let deleted_record = self
            .domain_registration_repo
            .delete(domain_registration_id.0, auth.actor_account_id().0)
            .await?
            .ok_or(DomainRegistrationError::DomainRegistrationNotFound(
                domain_registration_id,
            ))?
            .signal_new_events_available(&self.registry_change_notifier);

        let deleted: DomainRegistration = deleted_record.into();

        Ok(deleted)
    }

    pub async fn get_by_id(
        &self,
        domain_registration_id: DomainRegistrationId,
        auth: &AuthCtx,
    ) -> Result<DomainRegistration, DomainRegistrationError> {
        self.decide_on_registration(
            domain_registration_id,
            auth,
            CatalogOperation::ViewHostRegistration,
            None,
        )
        .await
    }

    /// The registration of `domain` in the environment `environment_id`, without an access
    /// check. The caller's own decision checks the registration's view.
    pub(crate) async fn get_in_environment_unchecked(
        &self,
        environment_id: EnvironmentId,
        domain: &Domain,
    ) -> Result<DomainRegistration, DomainRegistrationError> {
        Ok(self
            .domain_registration_repo
            .get_in_environment(environment_id.0, &domain.0)
            .await?
            .ok_or(DomainRegistrationError::DomainRegistrationByDomainNotFound(
                domain.clone(),
            ))?
            .into())
    }

    pub async fn get_in_environment_by_domain(
        &self,
        environment_id: EnvironmentId,
        domain: &Domain,
        auth: &AuthCtx,
    ) -> Result<DomainRegistration, DomainRegistrationError> {
        // Today's code checks only the registration here, not the environment's view.
        let environment = self.parent_environment(environment_id).await?;
        let record = self
            .domain_registration_repo
            .get_in_environment(environment_id.0, &domain.0)
            .await?;
        let view = domain_registration_check(
            environment_owner(&environment),
            Some(domain),
            EnvironmentDomainRegistrationVerb::View,
        );
        self.decisions
            .for_target(record.is_some())
            .decide(
                auth,
                Operation::single(
                    CatalogOperation::ViewHostRegistration,
                    Resource::Name(domain.0.clone()),
                    environment_target_of(&environment),
                ),
                view.clone(),
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    DomainRegistrationError::DomainRegistrationByDomainNotFound(domain.clone())
                })
            })?;

        Ok(record
            .ok_or(DomainRegistrationError::DomainRegistrationByDomainNotFound(
                domain.clone(),
            ))?
            .into())
    }

    pub async fn list_in_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<DomainRegistration>, DomainRegistrationError> {
        // Optimally this is fetched together with the grant data instead of up front
        // see EnvironmentService::list_in_application for a better pattern
        let environment = self.parent_environment(environment_id).await?;
        let listing = Operation::single(
            CatalogOperation::ListHostRegistrations,
            Resource::All,
            environment_target_of(&environment),
        );
        let view = environment_view_check(&environment);
        self.decisions
            .decide(auth, listing.clone(), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    DomainRegistrationError::ParentEnvironmentNotFound(environment_id)
                })
            })?;

        let domain_registrations: Vec<DomainRegistration> = self
            .domain_registration_repo
            .list_by_environment(environment_id.0)
            .await?
            .into_iter()
            .map(|r| r.into())
            .collect();

        // Each registration that the listing hands out gets its own view decision on its host.
        let mut visible = Vec::with_capacity(domain_registrations.len());
        for domain_registration in domain_registrations {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row_with_resource(
                    environment_target_of(&environment),
                    Resource::Name(domain_registration.domain.0.clone()),
                )
            });
            let check = domain_registration_check(
                environment_owner(&environment),
                Some(&domain_registration.domain),
                EnvironmentDomainRegistrationVerb::View,
            );
            if self.decisions.decide_row(auth, row, check).await? {
                visible.push(domain_registration);
            }
        }
        Ok(visible)
    }

    /// The environment `environment_id`, without an access check, as the parent of a
    /// registration: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, DomainRegistrationError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    DomainRegistrationError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })
    }

    /// The registration `domain_registration_id`, under one decision of `operation` on its host:
    /// today's view check of the registration, whose refusal is "registration not found", then
    /// today's check of `verb`, whose refusal keeps its error.
    async fn decide_on_registration(
        &self,
        domain_registration_id: DomainRegistrationId,
        auth: &AuthCtx,
        operation: CatalogOperation,
        verb: Option<EnvironmentDomainRegistrationVerb>,
    ) -> Result<DomainRegistration, DomainRegistrationError> {
        let record = self
            .domain_registration_repo
            .get_by_id(domain_registration_id.0)
            .await?
            .ok_or(DomainRegistrationError::DomainRegistrationNotFound(
                domain_registration_id,
            ))?;

        let owner = environment_owner_from_domain_registration(&record);
        let target = environment_target(
            AccountId(record.owner_account_id),
            ApplicationId(record.application_id),
            EnvironmentId(record.domain_registration.environment_id),
        );
        let domain_registration: DomainRegistration = record.domain_registration.into();
        let domain = Some(&domain_registration.domain);

        let view = domain_registration_check(
            owner.clone(),
            domain,
            EnvironmentDomainRegistrationVerb::View,
        );
        let checks = std::iter::once(view.clone())
            .chain(verb.map(|verb| domain_registration_check(owner, domain, verb)))
            .collect();
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    operation,
                    Resource::Name(domain_registration.domain.0.clone()),
                    target,
                ),
                checks,
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    DomainRegistrationError::DomainRegistrationNotFound(domain_registration_id)
                })
            })?;

        Ok(domain_registration)
    }

    pub fn validate_domain_for_http_api(
        &self,
        domain: &Domain,
    ) -> Result<(), DomainRegistrationError> {
        self.domain_matcher.validate_domain_for_http_api(domain)
    }

    pub fn validate_domain_for_mcp(&self, domain: &Domain) -> Result<(), DomainRegistrationError> {
        self.domain_matcher.validate_domain_for_mcp(domain)
    }
}

struct ReservedDomains {
    hosts: HashSet<String>,
}

impl ReservedDomains {
    fn new(reserved_domains: &[String]) -> anyhow::Result<Self> {
        let hosts = reserved_domains
            .iter()
            .map(|domain| {
                Domain::parse_host(domain).map_err(|error| {
                    anyhow::anyhow!(
                        "Invalid entry in domain_registration.reserved_domains: {error}"
                    )
                })
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self { hosts })
    }

    fn contains(&self, domain: &Domain) -> bool {
        self.hosts.contains(&domain.host())
    }
}

enum DomainMatcher {
    Unrestricted,
    Restricted {
        golem_apps_domain: String,
        golem_mcps_domain: String,
        valid_http_domain_regex: Regex,
        valid_mcp_domain_regex: Regex,
        allow_arbitrary_subdomains: bool,
    },
}

impl DomainMatcher {
    fn new(config: &AvailableDomainsConfig) -> anyhow::Result<Self> {
        match config {
            AvailableDomainsConfig::Unrestricted(_) => Ok(Self::Unrestricted),
            AvailableDomainsConfig::Restricted(restricted) => {
                let make_regex = |base| {
                    let escaped = regex::escape(base);
                    let pattern = if restricted.allow_arbitrary_subdomains {
                        format!("^([^\\.]+\\.)+{escaped}$")
                    } else {
                        format!("^[^\\.]+\\.{escaped}$")
                    };
                    Regex::new(&pattern)
                };

                Ok(Self::Restricted {
                    golem_apps_domain: restricted.golem_apps_domain.clone(),
                    golem_mcps_domain: restricted.golem_mcps_domain.clone(),
                    valid_http_domain_regex: make_regex(&restricted.golem_apps_domain)?,
                    valid_mcp_domain_regex: make_regex(&restricted.golem_mcps_domain)?,
                    allow_arbitrary_subdomains: restricted.allow_arbitrary_subdomains,
                })
            }
        }
    }

    fn validate_domain_for_http_api(&self, domain: &Domain) -> Result<(), DomainRegistrationError> {
        match self {
            Self::Unrestricted => Ok(()),
            Self::Restricted {
                valid_http_domain_regex,
                golem_apps_domain,
                allow_arbitrary_subdomains,
                ..
            } => {
                if valid_http_domain_regex.is_match(&domain.0) {
                    Ok(())
                } else {
                    Err(DomainRegistrationError::DomainNotValidForHttpApi {
                        domain: domain.clone(),
                        available_domain: golem_apps_domain.clone(),
                        allow_arbitrary_subdomains: *allow_arbitrary_subdomains,
                    })
                }
            }
        }
    }

    fn validate_domain_for_mcp(&self, domain: &Domain) -> Result<(), DomainRegistrationError> {
        match self {
            Self::Unrestricted => Ok(()),
            Self::Restricted {
                valid_mcp_domain_regex,
                golem_mcps_domain,
                allow_arbitrary_subdomains,
                ..
            } => {
                if valid_mcp_domain_regex.is_match(&domain.0) {
                    Ok(())
                } else {
                    Err(DomainRegistrationError::DomainNotValidForMcp {
                        domain: domain.clone(),
                        available_domain: golem_mcps_domain.clone(),
                        allow_arbitrary_subdomains: *allow_arbitrary_subdomains,
                    })
                }
            }
        }
    }

    fn domain_available_to_provision(&self, domain: &Domain) -> bool {
        match self {
            Self::Unrestricted => true,
            Self::Restricted {
                valid_http_domain_regex: golem_apps_domain_regex,
                valid_mcp_domain_regex: golem_mcps_domain_regex,
                ..
            } => {
                golem_apps_domain_regex.is_match(&domain.0)
                    || golem_mcps_domain_regex.is_match(&domain.0)
            }
        }
    }
}

pub(crate) fn environment_owner(environment: &Environment) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: environment.owner_account_email.clone(),
        application: environment.application_name.clone(),
        environment: environment.name.clone(),
    }
}

/// Today's card check of `verb` on the registration of `domain` in the environment of `owner`.
pub(crate) fn domain_registration_check(
    owner: EnvironmentOwnerPattern,
    domain: Option<&Domain>,
    verb: EnvironmentDomainRegistrationVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentDomainRegistration(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: domain
            .map(|domain| {
                EnvironmentDomainRegistrationResourcePattern::Domain(DomainNamePattern {
                    labels: domain
                        .0
                        .split('.')
                        .map(|label| DomainLabel(label.to_string()))
                        .collect(),
                })
            })
            .unwrap_or(EnvironmentDomainRegistrationResourcePattern::Any),
    })
}

fn environment_owner_from_domain_registration(
    domain_registration: &DomainRegistrationAuthRecord,
) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: AccountEmail::new(domain_registration.owner_account_email.clone()),
        application: ApplicationName(domain_registration.application_name.clone()),
        environment: EnvironmentName(domain_registration.environment_name.clone()),
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use golem_common::model::domain_registration::Domain;
    use golem_schema::Empty;

    use super::{
        AvailableDomainsConfig, DomainMatcher, ReservedDomains, RestrictedAvailableDomainsConfig,
    };

    fn domain(s: &str) -> Domain {
        Domain(s.to_string())
    }

    fn unrestricted() -> DomainMatcher {
        DomainMatcher::new(&AvailableDomainsConfig::Unrestricted(Empty {})).unwrap()
    }

    fn restricted(apps_base: &str, mcps_base: &str, allow_arbitrary: bool) -> DomainMatcher {
        DomainMatcher::new(&AvailableDomainsConfig::Restricted(
            RestrictedAvailableDomainsConfig {
                golem_apps_domain: apps_base.to_string(),
                golem_mcps_domain: mcps_base.to_string(),
                allow_arbitrary_subdomains: allow_arbitrary,
            },
        ))
        .unwrap()
    }

    #[test]
    fn reserved_domains_match_host_ignoring_case_port_and_trailing_dot() {
        let reserved = ReservedDomains::new(&["API.golem.example.com".to_string()]).unwrap();
        for candidate in [
            "api.golem.example.com",
            "Api.Golem.Example.Com",
            "api.golem.example.com:443",
            "api.golem.example.com:9881",
            "api.golem.example.com.",
        ] {
            assert!(reserved.contains(&domain(candidate)), "{candidate}");
        }
        for candidate in [
            "shop.golem.example.com",
            "api.golem.example.com.evil.test",
            "xapi.golem.example.com",
            "golem.example.com",
        ] {
            assert!(!reserved.contains(&domain(candidate)), "{candidate}");
        }
    }

    #[test]
    fn empty_reserved_domains_reserve_nothing() {
        let reserved = ReservedDomains::new(&[]).unwrap();
        assert!(!reserved.contains(&domain("api.golem.example.com")));
    }

    #[test]
    fn invalid_reserved_domain_is_rejected() {
        for invalid in [
            "",
            ":9881",
            "https://api.golem.example.com",
            "api.example.com/",
        ] {
            assert!(
                ReservedDomains::new(&[invalid.to_string()]).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn unrestricted_allows_any_domain() {
        let domain_matcher = unrestricted();
        assert!(domain_matcher.domain_available_to_provision(&domain("anything.example.com")));
        assert!(domain_matcher.domain_available_to_provision(&domain("foo.bar.baz")));
        assert!(domain_matcher.domain_available_to_provision(&domain("x")));
    }

    #[test]
    fn restricted_no_arbitrary_allows_apps_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(domain_matcher.domain_available_to_provision(&domain("myapp.apps.golem.cloud")));
    }

    #[test]
    fn restricted_no_arbitrary_allows_mcps_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(domain_matcher.domain_available_to_provision(&domain("mymcp.mcps.golem.cloud")));
    }

    #[test]
    fn restricted_no_arbitrary_rejects_bare_apps_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(!domain_matcher.domain_available_to_provision(&domain("apps.golem.cloud")));
    }

    #[test]
    fn restricted_no_arbitrary_rejects_bare_mcps_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(!domain_matcher.domain_available_to_provision(&domain("mcps.golem.cloud")));
    }

    #[test]
    fn restricted_no_arbitrary_rejects_deep_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(!domain_matcher.domain_available_to_provision(&domain("a.b.apps.golem.cloud")));
        assert!(!domain_matcher.domain_available_to_provision(&domain("a.b.mcps.golem.cloud")));
    }

    #[test]
    fn restricted_no_arbitrary_rejects_different_base() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(!domain_matcher.domain_available_to_provision(&domain("myapp.other.com")));
    }

    #[test]
    fn restricted_no_arbitrary_rejects_subdomain_with_dot_in_label() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(!domain_matcher.domain_available_to_provision(&domain(".apps.golem.cloud")));
        assert!(!domain_matcher.domain_available_to_provision(&domain(".mcps.golem.cloud")));
    }

    #[test]
    fn restricted_no_arbitrary_escapes_regex_special_chars_in_base() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(!domain_matcher.domain_available_to_provision(&domain("myapp.appsXgolemYcloud")));
        assert!(!domain_matcher.domain_available_to_provision(&domain("mymcp.mcpsXgolemYcloud")));
    }

    #[test]
    fn restricted_arbitrary_allows_apps_single_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(domain_matcher.domain_available_to_provision(&domain("myapp.apps.golem.cloud")));
    }

    #[test]
    fn restricted_arbitrary_allows_mcps_single_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(domain_matcher.domain_available_to_provision(&domain("mymcp.mcps.golem.cloud")));
    }

    #[test]
    fn restricted_arbitrary_allows_deep_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(domain_matcher.domain_available_to_provision(&domain("a.b.apps.golem.cloud")));
        assert!(domain_matcher.domain_available_to_provision(&domain("x.y.z.apps.golem.cloud")));
        assert!(domain_matcher.domain_available_to_provision(&domain("a.b.mcps.golem.cloud")));
        assert!(domain_matcher.domain_available_to_provision(&domain("x.y.z.mcps.golem.cloud")));
    }

    #[test]
    fn restricted_arbitrary_rejects_bare_base_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(!domain_matcher.domain_available_to_provision(&domain("apps.golem.cloud")));
        assert!(!domain_matcher.domain_available_to_provision(&domain("mcps.golem.cloud")));
    }

    #[test]
    fn restricted_arbitrary_rejects_different_base() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(!domain_matcher.domain_available_to_provision(&domain("myapp.other.com")));
    }

    #[test]
    fn restricted_arbitrary_escapes_regex_special_chars_in_base() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(!domain_matcher.domain_available_to_provision(&domain("myapp.appsXgolemYcloud")));
        assert!(!domain_matcher.domain_available_to_provision(&domain("mymcp.mcpsXgolemYcloud")));
    }

    #[test]
    fn http_api_valid_unrestricted() {
        let domain_matcher = unrestricted();
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("myapp.apps.golem.cloud"))
                .is_ok()
        );
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("mymcp.mcps.golem.cloud"))
                .is_ok()
        );
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("anything.example.com"))
                .is_ok()
        );
    }

    #[test]
    fn http_api_valid_apps_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("myapp.apps.golem.cloud"))
                .is_ok()
        );
    }

    #[test]
    fn http_api_invalid_mcps_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("mymcp.mcps.golem.cloud"))
                .is_err()
        );
    }

    #[test]
    fn http_api_invalid_unrelated_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("myapp.other.com"))
                .is_err()
        );
    }

    #[test]
    fn http_api_valid_apps_deep_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("a.b.apps.golem.cloud"))
                .is_ok()
        );
    }

    #[test]
    fn http_api_invalid_apps_deep_subdomain_when_arbitrary_disallowed() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_http_api(&domain("a.b.apps.golem.cloud"))
                .is_err()
        );
    }

    #[test]
    fn mcp_valid_unrestricted() {
        let domain_matcher = unrestricted();
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("mymcp.mcps.golem.cloud"))
                .is_ok()
        );
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("myapp.apps.golem.cloud"))
                .is_ok()
        );
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("anything.example.com"))
                .is_ok()
        );
    }

    #[test]
    fn mcp_valid_mcps_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("mymcp.mcps.golem.cloud"))
                .is_ok()
        );
    }

    #[test]
    fn mcp_invalid_apps_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("myapp.apps.golem.cloud"))
                .is_err()
        );
    }

    #[test]
    fn mcp_invalid_unrelated_domain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("myapp.other.com"))
                .is_err()
        );
    }

    #[test]
    fn mcp_valid_mcps_deep_subdomain() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", true);
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("a.b.mcps.golem.cloud"))
                .is_ok()
        );
    }

    #[test]
    fn mcp_invalid_mcps_deep_subdomain_when_arbitrary_disallowed() {
        let domain_matcher = restricted("apps.golem.cloud", "mcps.golem.cloud", false);
        assert!(
            domain_matcher
                .validate_domain_for_mcp(&domain("a.b.mcps.golem.cloud"))
                .is_err()
        );
    }
}
