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

use crate::log::LogColorize;
use crate::model::app::WithSource;
use crate::model::app_raw;
use crate::validation::ValidationBuilder;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentName;
use golem_common::model::http_api_deployment::HttpApiDeploymentScheme;
use std::path::Path;

pub(in crate::model::app) fn resolve_http_api_domain(
    validation: &mut ValidationBuilder,
    deployment: &app_raw::HttpApiDeployment,
    environment_name: &EnvironmentName,
    environment: Option<&app_raw::Environment>,
    local_server: Option<&WithSource<app_raw::LocalServer>>,
    source: &Path,
) -> Option<Domain> {
    resolve_deployment_domain(
        validation,
        deployment.domain.as_ref(),
        deployment.subdomain.as_ref(),
        environment_name,
        environment,
        local_server.map(|local_server| &local_server.value),
        |local_server| local_server.and_then(|local_server| local_server.custom_request_port),
        crate::config::DEFAULT_LOCAL_CUSTOM_REQUEST_PORT,
        crate::config::CLOUD_HTTP_API_DOMAIN,
        "HTTP API",
        source,
    )
}

pub(super) fn resolve_http_api_scheme(
    validation: &mut ValidationBuilder,
    scheme: Option<HttpApiDeploymentScheme>,
    environment_name: &EnvironmentName,
    environment: Option<&app_raw::Environment>,
    source: &Path,
) -> Option<HttpApiDeploymentScheme> {
    if let Some(scheme) = scheme {
        return Some(scheme);
    }

    match environment.and_then(|environment| environment.server.as_ref()) {
        Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Cloud)) => {
            Some(HttpApiDeploymentScheme::Https)
        }
        Some(app_raw::Server::Custom(_)) => {
            validation.add_error(format!(
                "HTTP API deployment in {} for custom server environment {} must define an explicit {}. The scheme is not inferred from the custom server management URL.",
                source.display().to_string().log_color_highlight(),
                environment_name.0.log_color_highlight(),
                "scheme".log_color_highlight(),
            ));
            None
        }
        Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Local)) | None => {
            Some(HttpApiDeploymentScheme::Http)
        }
    }
}

pub(super) fn resolve_mcp_domain(
    validation: &mut ValidationBuilder,
    deployment: &app_raw::McpDeployment,
    environment_name: &EnvironmentName,
    environment: Option<&app_raw::Environment>,
    local_server: Option<&WithSource<app_raw::LocalServer>>,
    source: &Path,
) -> Option<Domain> {
    resolve_deployment_domain(
        validation,
        deployment.domain.as_ref(),
        deployment.subdomain.as_ref(),
        environment_name,
        environment,
        local_server.map(|local_server| &local_server.value),
        |local_server| local_server.and_then(|local_server| local_server.mcp_port),
        crate::config::DEFAULT_LOCAL_MCP_PORT,
        crate::config::CLOUD_MCP_DOMAIN,
        "MCP",
        source,
    )
}

fn resolve_deployment_domain(
    validation: &mut ValidationBuilder,
    domain: Option<&app_raw::DeploymentDomain>,
    subdomain: Option<&app_raw::DeploymentSubdomain>,
    environment_name: &EnvironmentName,
    environment: Option<&app_raw::Environment>,
    local_server: Option<&app_raw::LocalServer>,
    local_port: impl Fn(Option<&app_raw::LocalServer>) -> Option<u16>,
    default_local_port: u16,
    cloud_domain: &str,
    deployment_kind: &str,
    source: &Path,
) -> Option<Domain> {
    match (domain, subdomain) {
        (Some(domain), None) => {
            let domain = Domain(domain.as_str().to_string());
            match domain.canonical() {
                Ok(canonical) if canonical == domain => Some(domain),
                Ok(canonical) => {
                    validation.add_error(format!(
                        "{} deployment domain {} in {} must be written in its canonical spelling: {}",
                        deployment_kind,
                        domain.0.log_color_highlight(),
                        source.display().to_string().log_color_highlight(),
                        canonical.0.log_color_highlight(),
                    ));
                    None
                }
                Err(_) => {
                    validation.add_error(format!(
                        "{} deployment domain {} in {} is not a valid domain",
                        deployment_kind,
                        domain.0.log_color_highlight(),
                        source.display().to_string().log_color_highlight(),
                    ));
                    None
                }
            }
        }
        (None, Some(subdomain)) => {
            let label = subdomain.as_str();
            if !is_valid_deployment_subdomain(label) {
                validation.add_error(invalid_deployment_subdomain_error(label, source));
                return None;
            }

            let Some(environment) = environment else {
                validation.add_error(format!(
                    "Cannot resolve {} deployment subdomain {} in {} because environment {} is not defined.",
                    deployment_kind,
                    label.log_color_highlight(),
                    source.display().to_string().log_color_highlight(),
                    environment_name.0.log_color_highlight(),
                ));
                return None;
            };

            let resolved_domain = match environment.server.as_ref() {
                Some(app_raw::Server::Custom(_)) => {
                    validation.add_error(format!(
                        "Cannot use {} deployment subdomain {} in {} for custom server environment {}. Use the {} field with a full domain instead.",
                        deployment_kind,
                        label.log_color_highlight(),
                        source.display().to_string().log_color_highlight(),
                        environment_name.0.log_color_highlight(),
                        "domain".log_color_highlight(),
                    ));
                    return None;
                }
                Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Cloud)) => {
                    Domain(format!("{label}.{cloud_domain}"))
                }
                Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Local)) | None => {
                    let local_port = local_port(local_server).unwrap_or(default_local_port);
                    Domain(format!("{label}.localhost:{}", local_port))
                }
            };

            Some(resolved_domain)
        }
        (Some(_), Some(subdomain)) => {
            validation.add_error(format!(
                "Deployment in {} cannot define both {} and {}. Use {} for a full domain, or {} for a built-in local/cloud server subdomain.",
                source.display().to_string().log_color_highlight(),
                "domain".log_color_highlight(),
                "subdomain".log_color_highlight(),
                "domain".log_color_highlight(),
                "subdomain".log_color_highlight(),
            ));
            if !is_valid_deployment_subdomain(subdomain.as_str()) {
                validation.add_error(invalid_deployment_subdomain_error(
                    subdomain.as_str(),
                    source,
                ));
            }
            None
        }
        (None, None) => {
            validation.add_error(format!(
                "Deployment in {} must define either {} or {}.",
                source.display().to_string().log_color_highlight(),
                "domain".log_color_highlight(),
                "subdomain".log_color_highlight(),
            ));
            None
        }
    }
}

fn is_valid_deployment_subdomain(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        && label
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && label
            .chars()
            .last()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
}

fn invalid_deployment_subdomain_error(label: &str, source: &Path) -> String {
    format!(
        "Invalid deployment subdomain {} in {}. Use a single lowercase DNS label without dots, ports, or URL schemes.",
        label.log_color_highlight(),
        source.display().to_string().log_color_highlight(),
    )
}
