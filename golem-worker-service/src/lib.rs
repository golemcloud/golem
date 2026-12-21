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

pub mod api;
pub mod bootstrap;
pub mod config;
pub mod custom_api;
pub mod denials;
pub mod grpcapi;
pub mod ingress;
pub mod invocation_session_token;
pub mod mcp;
pub mod metrics;
pub mod model;
pub mod path;
pub mod public_endpoint;
pub mod service;

use crate::bootstrap::Services;
use crate::config::WorkerServiceConfig;
use crate::ingress::TrustedIngress;
use crate::mcp::{McpOnlyEndpoint, make_mcp_endpoint};
use crate::public_endpoint::PublicEndpoint;
use crate::service::registry_event_subscriber::WorkerServiceRegistryInvalidationHandler;
use anyhow::{Context, anyhow};
use golem_common::poem::{
    CliClientInfoMiddleware, HttpMetrics, LazyEndpointExt, OpenTelemetryTracing, PrometheusExporter,
};
use golem_service_base::body_limit::RequestBodyLimit;
use golem_service_base::clients::registry::{GrpcRegistryService, RegistryService};
use golem_service_base::http_server;
use golem_service_base::model::auth::with_json_auth_errors;
use opentelemetry_sdk::trace::SdkTracer;
use poem::endpoint::BoxEndpoint;
use poem::listener::Acceptor;
use poem::middleware::{CookieJarManager, Cors};
use poem::{EndpointExt, Route};
use prometheus::Registry;
use std::sync::Arc;
use tokio::task::JoinSet;
use tracing::{Instrument, info};

/// The OpenAPI specification of the worker service, for `--dump-openapi-yaml`.
///
/// The dump builds the services from the default configuration and never serves a request, so
/// it uses a throwaway issuer instead of asking the registry for the installation's.
pub async fn openapi_yaml() -> anyhow::Result<String> {
    let config = WorkerServiceConfig::default();
    let services = Services::new(
        &config,
        golem_common::model::golem_issuer::GolemIssuer::generate(),
    )
    .await?;
    Ok(api::make_open_api_service(&services).spec_yaml())
}

#[cfg(test)]
test_r::enable!();

#[cfg(test)]
mod transport_test_support;

#[cfg(test)]
mod openapi_dump_tests {
    use test_r::test;

    #[test]
    async fn the_openapi_dump_needs_no_golem_issuer() {
        let yaml = crate::openapi_yaml().await.expect("dump");
        assert!(yaml.contains("openapi"), "{yaml}");
    }

    /// The server parses `revisionScan` from its string form `<index>-<revision>`, so the spec
    /// publishes the query parameter as a string. A client that serializes an object parameter
    /// by the form style would send its fields as separate parameters, and the scan would start
    /// again instead of continuing.
    #[test]
    async fn the_revision_scan_of_a_single_entry_read_is_a_string_parameter() {
        let yaml = crate::openapi_yaml().await.expect("dump");
        let spec: serde_yaml::Value = serde_yaml::from_str(&yaml).expect("spec");
        let parameters = &spec["paths"]["/v1/runtime/envs/{environment_id}/agents/{agent_id}/oplog/{oplog_index}"]
            ["get"]["parameters"];
        let revision_scan = parameters
            .as_sequence()
            .expect("the single-entry read has parameters")
            .iter()
            .find(|parameter| parameter["name"].as_str() == Some("revisionScan"))
            .expect("the single-entry read has a revisionScan parameter");
        assert_eq!(
            revision_scan["schema"]["type"].as_str(),
            Some("string"),
            "{revision_scan:?}"
        );
    }
}

#[cfg(test)]
mod server_information_tests {
    use super::*;
    use golem_common::model::VersionInfo;
    use golem_common::model::golem_issuer::GolemIssuer;
    use poem::{Endpoint, Request};
    use test_r::test;

    #[test]
    async fn server_id_is_the_worker_services_registry_issuer() {
        let issuer: GolemIssuer = "https://id.example/golem".parse().unwrap();
        let services = Services::new(&WorkerServiceConfig::default(), issuer.clone())
            .await
            .unwrap();
        let api = with_json_auth_errors(api::make_open_api_service(&services));
        let response = api
            .get_response(Request::builder().uri("/version".parse().unwrap()).finish())
            .await;

        assert_eq!(response.status(), http::StatusCode::OK);
        let version: VersionInfo = response.into_body().into_json().await.unwrap();
        assert_eq!(version.server_id, issuer.as_str());
    }
}

pub struct RunDetails {
    pub http_port: u16,
    pub grpc_port: u16,
    pub custom_request_port: u16,
    pub mcp_port: u16,
}

pub struct TrafficReadyEndpoints {
    pub grpc_port: u16,
    pub custom_request_port: u16,
    pub mcp_port: u16,
    pub api_endpoint: BoxEndpoint<'static>,
    /// The endpoint that the custom request port serves: HTTP API and MCP deployments,
    /// chosen by the request's host. See [`PublicEndpoint`].
    pub public_endpoint: BoxEndpoint<'static>,
    /// Decides which peers may set a request's public origin with `X-Forwarded-*` headers.
    pub trusted_ingress: TrustedIngress,
}

#[derive(Clone)]
pub struct WorkerService {
    config: WorkerServiceConfig,
    prometheus_registry: Registry,
    services: Services,
}

impl WorkerService {
    pub async fn new(
        config: WorkerServiceConfig,
        prometheus_registry: Registry,
    ) -> anyhow::Result<Self> {
        config.validate_http_limits().map_err(anyhow::Error::msg)?;
        // The registry stores the installation's Golem issuer; the worker service asks for it at startup.
        let golem_issuer = GrpcRegistryService::new(&config.registry_service)
            .get_golem_issuer()
            .await
            .context(
                "Failed to get the Golem issuer of the installation from the registry service",
            )?;
        let services: Services = Services::new(&config, golem_issuer).await?;

        Ok(Self {
            config,
            prometheus_registry,
            services,
        })
    }

    pub async fn run(
        &self,
        join_set: &mut JoinSet<anyhow::Result<()>>,
        tracer: Option<SdkTracer>,
    ) -> anyhow::Result<RunDetails> {
        let registry_service = self.services.registry_service.clone();
        let component_service = self.services.component_service.clone();
        let agent_resolution_cache = self.services.agent_resolution_cache.clone();
        let agent_types = self.services.agent_types.clone();
        let route_resolver = self.services.route_resolver.clone();
        let auth_service = self.services.auth_service.clone();
        let mcp_capability_lookup = self.services.mcp_capability_lookup.clone();
        let registry_freshness = self.services.registry_freshness.clone();
        join_set.spawn(async move {
            WorkerServiceRegistryInvalidationHandler::run(
                registry_service,
                component_service,
                agent_resolution_cache,
                agent_types,
                route_resolver,
                auth_service,
                mcp_capability_lookup,
                registry_freshness,
                None,
            )
            .await;
            Ok(())
        });

        let grpc_port = self.start_grpc_server(join_set).await?;
        let http_port = self.start_http_server(join_set, tracer.clone()).await?;
        let (custom_request_port, _) = self
            .start_api_gateway_server(join_set, tracer.clone())
            .await?;
        let mcp_port = self.start_mcp_server(join_set, tracer).await?;

        info!(
            "Started worker service on ports: http: {}, grpc: {}, gateway: {}, mcp: {}",
            http_port, grpc_port, custom_request_port, mcp_port
        );

        Ok(RunDetails {
            http_port,
            grpc_port,
            custom_request_port,
            mcp_port,
        })
    }

    /// Endpoints are only valid until joinset is dropped
    pub async fn start_endpoints(
        &self,
        join_set: &mut JoinSet<Result<(), anyhow::Error>>,
        tracer: Option<SdkTracer>,
    ) -> Result<TrafficReadyEndpoints, anyhow::Error> {
        let registry_service = self.services.registry_service.clone();
        let component_service = self.services.component_service.clone();
        let agent_resolution_cache = self.services.agent_resolution_cache.clone();
        let agent_types = self.services.agent_types.clone();
        let route_resolver = self.services.route_resolver.clone();
        let auth_service = self.services.auth_service.clone();
        let mcp_capability_lookup = self.services.mcp_capability_lookup.clone();
        let registry_freshness = self.services.registry_freshness.clone();
        join_set.spawn(async move {
            WorkerServiceRegistryInvalidationHandler::run(
                registry_service,
                component_service,
                agent_resolution_cache,
                agent_types,
                route_resolver,
                auth_service,
                mcp_capability_lookup,
                registry_freshness,
                None,
            )
            .await;
            Ok(())
        });

        let grpc_port = self.start_grpc_server(join_set).await?;
        let (custom_request_port, public_endpoint) = self
            .start_api_gateway_server(join_set, tracer.clone())
            .await?;
        let mcp_port = self.start_mcp_server(join_set, tracer).await?;
        let api_endpoint = with_json_auth_errors(api::make_open_api_service(&self.services))
            .with(self.api_body_limit())
            .boxed();

        Ok(TrafficReadyEndpoints {
            grpc_port,
            api_endpoint,
            mcp_port,
            custom_request_port,
            public_endpoint: public_endpoint.boxed(),
            trusted_ingress: self.trusted_ingress(),
        })
    }

    async fn start_grpc_server(
        &self,
        join_set: &mut JoinSet<anyhow::Result<()>>,
    ) -> Result<u16, anyhow::Error> {
        grpcapi::start_grpc_server(
            self.config.socket_addr(self.config.grpc.port),
            &self.config.grpc,
            self.services.clone(),
            join_set,
        )
        .await
        .context("gRPC server failed")
    }

    async fn start_http_server(
        &self,
        join_set: &mut JoinSet<anyhow::Result<()>>,
        tracer: Option<SdkTracer>,
    ) -> Result<u16, anyhow::Error> {
        let api_service = api::make_open_api_service(&self.services);

        let ui = api_service.swagger_ui();
        let spec = api_service.spec_endpoint_yaml();
        let metrics = PrometheusExporter::new(self.prometheus_registry.clone());

        let cors = Cors::new()
            .allow_origin_regex(&self.config.cors_origin_regex)
            .allow_credentials(true);

        let app = Route::new()
            .nest("/", with_json_auth_errors(api_service))
            .nest("/docs", ui)
            .nest("/specs", spec)
            .nest("/metrics", metrics)
            .with(self.api_body_limit())
            .with(CookieJarManager::new())
            .with(cors)
            .with(CliClientInfoMiddleware::new())
            .with_if_lazy(tracer.is_some(), || {
                OpenTelemetryTracing::new(tracer.unwrap())
            });

        let acceptor =
            golem_service_base::net::bind_poem_acceptor(self.config.socket_addr(self.config.port))?;
        let port = acceptor.local_addr()[0]
            .as_socket_addr()
            .expect("socket address")
            .port();

        let http_server_config = self.config.http_server.clone();
        join_set.spawn(
            async move {
                http_server::run(acceptor, app, http_server_config)
                    .await
                    .map_err(|e| e.into())
            }
            .in_current_span(),
        );

        Ok(port)
    }

    fn trusted_ingress(&self) -> TrustedIngress {
        TrustedIngress::new(&self.config.route_resolver.trusted_ingress_addresses)
    }

    fn api_body_limit(&self) -> RequestBodyLimit {
        RequestBodyLimit::new(self.config.body_limits.api)
    }

    fn mcp_endpoint(&self) -> BoxEndpoint<'static> {
        make_mcp_endpoint(&self.services, self.config.body_limits.mcp)
    }

    async fn start_api_gateway_server(
        &self,
        join_set: &mut JoinSet<anyhow::Result<()>>,
        tracer: Option<SdkTracer>,
    ) -> Result<(u16, Arc<BoxEndpoint<'static>>), anyhow::Error> {
        let public_endpoint = PublicEndpoint::new(
            self.trusted_ingress(),
            self.services.route_resolver.clone(),
            self.services.mcp_capability_lookup.clone(),
            Route::new()
                .nest("/", custom_api::make_custom_api_endpoint(&self.services))
                .boxed(),
            self.mcp_endpoint(),
        );
        let route: Arc<BoxEndpoint<'static>> = Arc::new(
            public_endpoint
                .with(HttpMetrics)
                .with_if_lazy(tracer.is_some(), || {
                    OpenTelemetryTracing::new(tracer.unwrap())
                })
                .boxed(),
        );
        let served_route = route.clone();

        let acceptor = golem_service_base::net::bind_poem_acceptor(
            self.config.socket_addr(self.config.custom_request_port),
        )?;
        let port = acceptor.local_addr()[0]
            .as_socket_addr()
            .expect("socket address")
            .port();

        let http_server_config = self.config.http_server.clone();
        join_set.spawn(
            async move {
                http_server::run(acceptor, served_route, http_server_config)
                    .await
                    .map_err(|err| anyhow!(err).context("API Gateway server failed"))
            }
            .in_current_span(),
        );

        Ok((port, route))
    }

    async fn start_mcp_server(
        &self,
        join_set: &mut JoinSet<anyhow::Result<()>>,
        tracer: Option<SdkTracer>,
    ) -> anyhow::Result<u16> {
        let acceptor = golem_service_base::net::bind_poem_acceptor(
            self.config.socket_addr(self.config.mcp_port),
        )?;

        let port = acceptor.local_addr()[0]
            .as_socket_addr()
            .expect("socket address")
            .port();

        let route = McpOnlyEndpoint::new(
            self.trusted_ingress(),
            self.services.mcp_capability_lookup.clone(),
            self.mcp_endpoint(),
        )
        .with(HttpMetrics)
        .with_if_lazy(tracer.is_some(), || {
            OpenTelemetryTracing::new(tracer.unwrap())
        });

        let http_server_config = self.config.http_server.clone();
        join_set.spawn(
            async move {
                http_server::run(acceptor, route, http_server_config)
                    .await
                    .map_err(|err| anyhow!(err).context("MCP server gateway failed"))
            }
            .in_current_span(),
        );

        Ok(port)
    }
}
