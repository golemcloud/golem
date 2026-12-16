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

use golem_client::api::{RegistryServiceClient, RegistryServiceCreateDomainRegistrationError};
use golem_common::model::api::error_code;
use golem_common::model::domain_registration::{Domain, DomainRegistrationCreation};
use golem_test_framework::components::registry_service::RESERVED_DOMAIN;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::TestDslExtended;
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{RegistryEnv, env_path, share_permissions};
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

#[test]
#[tracing::instrument]
async fn register_and_fetch_domain(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let domain = Domain("test1.golem.cloud".to_string());

    let domain_registration = client
        .create_domain_registration(
            &env.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await?;

    assert_eq!(domain_registration.domain, domain);

    {
        let fetched_domain_registration = client
            .get_domain_registration(&domain_registration.id.0)
            .await?;
        assert_eq!(fetched_domain_registration, domain_registration);
    }

    {
        let fetched_domain_registration = client
            .get_environment_domain_registration(&env.id.0, &domain.0)
            .await?;
        assert_eq!(fetched_domain_registration, domain_registration);
    }

    {
        let result = client
            .list_environment_domain_registrations(&env.id.0)
            .await?;
        assert_eq!(result.values, vec![domain_registration]);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn granted_domain_view_works_without_environment_view(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        user: owner,
        client: owner_client,
        env,
    } = RegistryEnv::new(deps).await?;

    // Domain registration is globally unique, so this must not collide with any other test's
    // domain (see register_and_fetch_domain and the other_users_* tests).
    let domain = Domain("test6.golem.cloud".to_string());
    let domain_registration = owner_client
        .create_domain_registration(
            &env.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await?;

    let grantee = deps.user().await?;
    let grantee_client = grantee.registry_service_client().await;

    // Before any grant the by-domain lookup is not visible to the grantee.
    let before = grantee_client
        .get_environment_domain_registration(&env.id.0, &domain.0)
        .await;
    assert_api_error(&before, 404, error_code::DOMAIN_REGISTRATION_NOT_FOUND);

    // Grant view on this ONE domain registration only — no environment-view permission.
    share_permissions(
        &owner,
        &grantee,
        "domain-view",
        vec![format!(
            "environment.domain-registration({}) @ {} : view : {}",
            env_path(&owner, &env),
            grantee.account_email.as_str(),
            domain.0,
        )],
    )
    .await?;

    // With only the resource grant the by-domain lookup now succeeds, matching the by-id lookup.
    let fetched = grantee_client
        .get_environment_domain_registration(&env.id.0, &domain.0)
        .await?;
    assert_eq!(fetched, domain_registration);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_domain(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let domain = client
        .create_domain_registration(
            &env.id.0,
            &DomainRegistrationCreation {
                domain: Domain("test2.golem.cloud".to_string()),
            },
        )
        .await?;

    client.delete_domain_registration(&domain.id.0).await?;

    {
        let result = client.get_domain_registration(&domain.id.0).await;
        assert_api_error(&result, 404, error_code::DOMAIN_REGISTRATION_NOT_FOUND);
    }

    {
        let result = client
            .list_environment_domain_registrations(&env.id.0)
            .await?;
        assert!(result.values.is_empty())
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn other_users_cannot_see_domain(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv {
        client: client_1,
        env,
        ..
    } = RegistryEnv::new(deps).await?;
    let user_2 = deps.user().await?;
    let client_2 = user_2.registry_service_client().await;

    let domain = client_1
        .create_domain_registration(
            &env.id.0,
            &DomainRegistrationCreation {
                domain: Domain("test3.golem.cloud".to_string()),
            },
        )
        .await?;

    {
        let result = client_2.get_domain_registration(&domain.id.0).await;
        assert_api_error(&result, 404, error_code::DOMAIN_REGISTRATION_NOT_FOUND);
    }

    {
        let result = client_2
            .get_environment_domain_registration(&env.id.0, &domain.domain.0)
            .await;
        assert_api_error(&result, 404, error_code::DOMAIN_REGISTRATION_NOT_FOUND);
    }

    {
        let result = client_2
            .list_environment_domain_registrations(&env.id.0)
            .await;
        assert_api_error(&result, 404, error_code::ENVIRONMENT_NOT_FOUND);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn registering_domains_twice_fails(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv {
        client: client_1,
        env: env_1,
        ..
    } = RegistryEnv::new(deps).await?;
    let RegistryEnv {
        client: client_2,
        env: env_2,
        ..
    } = RegistryEnv::new(deps).await?;

    let domain = Domain("test4.golem.cloud".to_string());

    client_1
        .create_domain_registration(
            &env_1.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await?;

    let result = client_2
        .create_domain_registration(
            &env_2.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await;

    assert_api_error(&result, 409, error_code::DOMAIN_ALREADY_EXISTS);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn domain_can_be_reused_after_deletion(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        client: client_1,
        env: env_1,
        ..
    } = RegistryEnv::new(deps).await?;
    let RegistryEnv {
        client: client_2,
        env: env_2,
        ..
    } = RegistryEnv::new(deps).await?;

    let domain = Domain("test5.golem.cloud".to_string());

    let domain_registration = client_1
        .create_domain_registration(
            &env_1.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await?;

    client_1
        .delete_domain_registration(&domain_registration.id.0)
        .await?;

    let second_domain_registration = client_2
        .create_domain_registration(
            &env_2.id.0,
            &DomainRegistrationCreation {
                domain: domain.clone(),
            },
        )
        .await?;

    assert_eq!(second_domain_registration.domain, domain);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn reserved_domain_cannot_be_registered(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    for domain in [
        RESERVED_DOMAIN.to_string(),
        format!("{RESERVED_DOMAIN}:443"),
    ] {
        let error = client
            .create_domain_registration(
                &env.id.0,
                &DomainRegistrationCreation {
                    domain: Domain(domain.clone()),
                },
            )
            .await
            .unwrap_err();
        let golem_client::Error::Item(RegistryServiceCreateDomainRegistrationError::Error400(body)) =
            error
        else {
            panic!("expected a reserved domain error for {domain}, got {error:?}")
        };
        assert_eq!(body.code, error_code::DOMAIN_RESERVED);
    }

    client
        .create_domain_registration(
            &env.id.0,
            &DomainRegistrationCreation {
                domain: Domain(format!("{}.{RESERVED_DOMAIN}", env.id)),
            },
        )
        .await?;

    Ok(())
}

/// A domain spelling that registration rejects, the error code it answers with, and the canonical
/// spelling that the error suggests, if any.
struct CanonicalSpellingCase {
    domain: String,
    code: &'static str,
    suggested: Option<String>,
}

#[test]
#[tracing::instrument]
async fn domain_must_be_registered_in_its_canonical_spelling(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let canonical = format!("{}.golem.cloud", env.id);
    for CanonicalSpellingCase {
        domain,
        code,
        suggested,
    } in [
        CanonicalSpellingCase {
            domain: canonical.to_uppercase(),
            code: error_code::DOMAIN_NOT_CANONICAL,
            suggested: Some(canonical.clone()),
        },
        CanonicalSpellingCase {
            domain: format!("{canonical}."),
            code: error_code::DOMAIN_NOT_CANONICAL,
            suggested: Some(canonical.clone()),
        },
        CanonicalSpellingCase {
            domain: "[0:0::1]:9006".to_string(),
            code: error_code::DOMAIN_NOT_CANONICAL,
            suggested: Some("[::1]:9006".to_string()),
        },
        CanonicalSpellingCase {
            domain: format!("https://{canonical}"),
            code: error_code::INVALID_DOMAIN,
            suggested: None,
        },
    ] {
        let error = client
            .create_domain_registration(
                &env.id.0,
                &DomainRegistrationCreation {
                    domain: Domain(domain.clone()),
                },
            )
            .await
            .unwrap_err();
        let golem_client::Error::Item(RegistryServiceCreateDomainRegistrationError::Error400(body)) =
            error
        else {
            panic!("expected {code} for {domain}, got {error:?}")
        };
        assert_eq!(body.code, code, "{domain}");
        if let Some(suggested) = suggested {
            assert!(
                body.errors
                    .iter()
                    .any(|error| error.ends_with(&format!(": {suggested}"))),
                "{domain}: {:?}",
                body.errors
            );
        }
    }

    client
        .create_domain_registration(
            &env.id.0,
            &DomainRegistrationCreation {
                domain: Domain(canonical),
            },
        )
        .await?;

    Ok(())
}
