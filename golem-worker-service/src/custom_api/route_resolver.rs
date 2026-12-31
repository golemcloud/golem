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

use super::RichRouteSecurity;
use super::api_definition_lookup::{ApiDefinitionLookupError, HttpApiDefinitionsLookup};
use super::model::RichCompiledRoute;
use super::openapi::{OpenApiInputs, OpenApiKey};
use crate::config::RouteResolverConfig;
use crate::custom_api::{
    OidcCallbackBehaviour, OidcPkceBehaviour, RichRouteBehaviour, RichSecuritySchemeRouteSecurity,
};
use crate::ingress::TrustedIngress;
use golem_common::SafeDisplay;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::security_scheme::{SecuritySchemeId, SecuritySchemeLogin};
use golem_schema::http::HttpRequestTarget;
use golem_service_base::custom_api::router::Router;
use golem_service_base::custom_api::{
    CompiledRoutes, CorsOptions, MountFileSource, OriginPattern, PathSegment, RouteMatch,
    RouteSecurity, SecuritySchemeDetails, pkce_authorization_path, pkce_token_path,
};
use golem_service_support::cache::SimpleCache;
use golem_service_support::cache::{BackgroundEvictionMode, Cache, FullCacheEvictionMode};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::Instant;
use tracing::debug;

pub struct ResolvedRouteEntry {
    pub domain: Domain,
    pub public_scheme: String,
    pub public_authority: String,
    pub route: Arc<RichCompiledRoute>,
    pub captured_path_parameters: Vec<String>,
    pub request_target: HttpRequestTarget,
    pub openapi_inputs: Option<Arc<OpenApiInputs>>,
}

#[derive(Debug, thiserror::Error)]
pub enum RouteResolverError {
    #[error("Could not get domain from request: {0}")]
    CouldNotGetDomainFromRequest(String),
    #[error("Could not build router for domain")]
    CouldNotBuildRouter,
    #[error("No matching route for request")]
    NoMatchingRoute,
    #[error("No deployment for domain")]
    UnknownSite,
    #[error("Could not decode request path: {0}")]
    MalformedPath(String),
}

impl SafeDisplay for RouteResolverError {
    fn to_safe_string(&self) -> String {
        self.to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DomainApiCacheKey {
    domain: Domain,
    generation: u64,
}

type DomainApiCache = Cache<DomainApiCacheKey, (), Arc<DomainHttpApi>, ()>;

// One initial snapshot admission and two retries for invalidation or expiry races.
// Persistent churn fails the request rather than serving stale routes or retrying forever.
const MAX_SNAPSHOT_ADMISSION_ATTEMPTS: usize = 3;

pub struct RouteResolver {
    domain_api_cache: Option<DomainApiCache>,
    generation: Arc<AtomicU64>,
    max_age: Duration,
    api_definition_lookup: Arc<dyn HttpApiDefinitionsLookup>,
    trusted_ingress: TrustedIngress,
}

impl RouteResolver {
    pub fn new(
        config: &RouteResolverConfig,
        api_definition_lookup: Arc<dyn HttpApiDefinitionsLookup>,
    ) -> Self {
        Self {
            domain_api_cache: (config.router_cache_max_capacity > 0
                && !config.router_cache_ttl.is_zero())
            .then(|| {
                Cache::new(
                    Some(config.router_cache_max_capacity),
                    FullCacheEvictionMode::LeastRecentlyUsed(1),
                    BackgroundEvictionMode::OlderThan {
                        ttl: config.router_cache_ttl,
                        period: config.router_cache_eviction_period,
                    },
                    "route_resolver_routers",
                )
            }),
            generation: Arc::new(AtomicU64::new(0)),
            max_age: config.router_cache_ttl,
            api_definition_lookup,
            trusted_ingress: TrustedIngress::new(&config.trusted_ingress_addresses),
        }
    }

    pub async fn resolve_matching_route(
        &self,
        request: &poem::Request,
    ) -> Result<ResolvedRouteEntry, RouteResolverError> {
        self.resolve_matching_route_for_method(request, request.method())
            .await
    }

    pub async fn resolve_matching_route_for_method(
        &self,
        request: &poem::Request,
        method: &http::Method,
    ) -> Result<ResolvedRouteEntry, RouteResolverError> {
        let request_target = HttpRequestTarget::parse(
            request
                .uri()
                .path_and_query()
                .ok_or_else(|| RouteResolverError::MalformedPath("unsafe-path".into()))?
                .as_str(),
        )
        .map_err(RouteResolverError::MalformedPath)?;
        let public_origin = self
            .public_origin(request)
            .map_err(RouteResolverError::CouldNotGetDomainFromRequest)?;
        let domain = Domain(public_origin.authority.clone());
        debug!("Resolving router for domain: {domain}");

        let domain_api = match request.extensions().get::<AdmittedDomainApi>() {
            Some(admitted) if admitted.domain == domain => admitted.api.clone(),
            _ => self.get_or_build_domain_api(&domain).await?,
        };
        if !domain_api.domain_exists {
            return Err(RouteResolverError::UnknownSite);
        }

        let path_segments: Vec<&str> = request_target
            .segments()
            .iter()
            .map(String::as_str)
            .collect();

        let (route_entry, captured_path_parameters) = domain_api
            .select(method, &path_segments, request_target.trailing_slash())
            .ok_or(RouteResolverError::NoMatchingRoute)?;

        debug!("Resolved route entry: {route_entry:?}");

        Ok(ResolvedRouteEntry {
            domain,
            public_scheme: public_origin.scheme,
            public_authority: public_origin.authority,
            captured_path_parameters,
            request_target,
            route: route_entry.clone(),
            openapi_inputs: domain_api.openapi_inputs.clone(),
        })
    }

    pub(crate) fn public_origin(
        &self,
        request: &poem::Request,
    ) -> Result<super::http_envelope::Origin, String> {
        super::http_envelope::origin_from_request(request, self.trusted_ingress.is_trusted(request))
            .map_err(|_| "Invalid request origin".to_string())
    }

    /// Admits the domain's routing snapshot for the request and returns whether the domain has
    /// an active HTTP API deployment. Route resolution of the same request reuses the admitted
    /// snapshot, so the request fetches the domain's routes at most once.
    pub async fn admit_domain(
        &self,
        request: &mut poem::Request,
        domain: &Domain,
    ) -> Result<bool, RouteResolverError> {
        let api = self.get_or_build_domain_api(domain).await?;
        let domain_exists = api.domain_exists;
        request.extensions_mut().insert(AdmittedDomainApi {
            domain: domain.clone(),
            api,
        });
        Ok(domain_exists)
    }

    pub async fn invalidate_domain(&self, _domain: &Domain) {
        self.clear_all().await;
    }

    pub async fn clear_all(&self) {
        // Pending lookups do not yet identify their environment. A global generation
        // fences them too, without allowing an old fill to replace a current snapshot.
        // Late old-generation fills remain unreachable and expire through normal eviction.
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(cache) = &self.domain_api_cache {
            for key in cache.keys().await {
                if key.generation < generation {
                    cache.remove_if_cached(&key, |_| true).await;
                }
            }
        }
    }

    pub async fn invalidate_domains_for_environment(&self, _environment_id: EnvironmentId) {
        self.clear_all().await;
    }

    async fn get_or_build_domain_api(
        &self,
        domain: &Domain,
    ) -> Result<Arc<DomainHttpApi>, RouteResolverError> {
        for _ in 0..MAX_SNAPSHOT_ADMISSION_ATTEMPTS {
            let generation = self.generation.load(Ordering::SeqCst);
            let key = DomainApiCacheKey {
                domain: domain.clone(),
                generation,
            };
            let lookup = self.api_definition_lookup.clone();
            let domain = domain.clone();
            let fetch = move || async move {
                Self::fetch_and_build_domain_api(lookup, &domain)
                    .await
                    .map(Arc::new)
            };
            let result = match &self.domain_api_cache {
                Some(cache) => cache.get_or_insert_simple_spawned(&key, fetch).await,
                None => fetch().await,
            };
            if self.generation.load(Ordering::SeqCst) != generation {
                continue;
            }
            let api = result.map_err(|_| RouteResolverError::CouldNotBuildRouter)?;
            if let Some(cache) = &self.domain_api_cache
                && api.created_at.elapsed() >= self.max_age
            {
                cache
                    .remove_if_cached(&key, |value| Arc::ptr_eq(value, &api))
                    .await;
                continue;
            }
            // This check admits the snapshot. Later invalidations must not change
            // the routing, policy or immutable file index of an admitted request.
            if self.generation.load(Ordering::SeqCst) == generation {
                return Ok(api);
            }
        }
        Err(RouteResolverError::CouldNotBuildRouter)
    }

    async fn fetch_and_build_domain_api(
        lookup: Arc<dyn HttpApiDefinitionsLookup>,
        domain: &Domain,
    ) -> Result<DomainHttpApi, ()> {
        let compiled_routes = lookup.get(domain).await;

        let compiled_routes = match compiled_routes {
            Ok(value) => value,
            Err(ApiDefinitionLookupError::UnknownSite(_)) => {
                return Ok(DomainHttpApi {
                    domain_exists: false,
                    created_at: Instant::now(),
                    reserved: [Router::new(), Router::new()],
                    typed: [Router::new(), Router::new()],
                    mounts: Arc::new(Vec::new()),
                    openapi_inputs: None,
                });
            }
            Err(ApiDefinitionLookupError::InternalError(err)) => {
                tracing::warn!("Failed to build router for domain {domain}: {err:?}");
                return Err(());
            }
        };

        let finalized_routes = match Self::finalize_routes(compiled_routes, domain).await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!("Failed to finalize routes for domain {domain}: {err:?}");
                return Err(());
            }
        };

        let finalized_routes: Vec<_> = finalized_routes.into_iter().map(Arc::new).collect();
        let openapi_inputs = finalized_routes.iter().find_map(|route| {
            if let RichRouteBehaviour::OpenApiSpec(behavior) = &route.behavior {
                let public_origin = behavior.scheme.origin(domain);
                Some(Arc::new(OpenApiInputs {
                    key: OpenApiKey::from_inputs(&public_origin, &finalized_routes),
                    public_origin,
                    routes: finalized_routes.clone(),
                }))
            } else {
                None
            }
        });

        let (mounts, concrete_routes): (Vec<_>, Vec<_>) = finalized_routes
            .into_iter()
            .filter(|route| !matches!(route.behavior, RichRouteBehaviour::CorsPreflight(_)))
            .partition(|route| matches!(route.route_match, RouteMatch::MountPrefix));
        let (reserved, typed): (Vec<_>, Vec<_>) = concrete_routes.into_iter().partition(|route| {
            matches!(
                route.behavior,
                RichRouteBehaviour::OidcCallback(_)
                    | RichRouteBehaviour::OidcPkceAuthorize(_)
                    | RichRouteBehaviour::OidcPkceToken(_)
                    | RichRouteBehaviour::WebhookCallback(_)
                    | RichRouteBehaviour::OpenApiSpec(_)
            )
        });
        validate_reserved_bindings(&reserved, &typed)?;
        let mut mounts = mounts;
        mounts.sort_by(|a, b| mount_specificity(&b.path).cmp(mount_specificity(&a.path)));

        Ok(DomainHttpApi {
            domain_exists: true,
            reserved: build_router(reserved)?,
            typed: build_router(typed)?,
            mounts: Arc::new(mounts),
            openapi_inputs,
            created_at: Instant::now(),
        })
    }

    async fn finalize_routes(
        compiled_routes: CompiledRoutes,
        domain: &Domain,
    ) -> Result<Vec<RichCompiledRoute>, String> {
        let public_origin = compiled_routes
            .routes
            .iter()
            .find_map(|route| match &route.behavior {
                golem_service_base::custom_api::RouteBehaviour::OpenApiSpec(behavior) => {
                    Some(behavior.scheme.origin(domain))
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                golem_common::model::http_api_deployment::HttpApiDeploymentScheme::Https
                    .origin(domain)
            });
        let public_origin_url = url::Url::parse(&public_origin)
            .map_err(|error| format!("invalid deployment public origin: {error}"))?;
        let security_schemes: HashMap<_, _> = compiled_routes
            .security_schemes
            .into_iter()
            .map(|(id, details)| (id, Arc::new(details)))
            .collect();

        let mut enriched_routes = Vec::with_capacity(compiled_routes.routes.len());

        for route in compiled_routes.routes {
            route.route_match.validate(&route.path, &route.behavior)?;
            let security = compile_route_security(&security_schemes, route.security);

            let enriched = RichCompiledRoute {
                account_id: compiled_routes.account_id,
                account_email: compiled_routes.account_email.clone(),
                environment_id: compiled_routes.environment_id,
                deployment_revision: compiled_routes.deployment_revision,
                route_id: route.route_id,
                route_match: route.route_match,
                path: route.path,
                behavior: route.behavior.into(),
                security,
                cors: route.cors,
            };

            enriched_routes.push(enriched);
        }

        let mut schemes = security_schemes.values().collect::<Vec<_>>();
        schemes.sort_by_key(|scheme| scheme.id);
        for scheme in schemes {
            if scheme.redirect_url.url().origin() != public_origin_url.origin() {
                return Err(format!(
                    "OIDC callback origin for security scheme {} does not match {public_origin}",
                    scheme.id
                ));
            }
            // Schemes are mutable independently of the selected deployment.
            let target = match HttpRequestTarget::parse(scheme.redirect_url.url().path()) {
                Ok(target) => target,
                Err(error) => {
                    return Err(format!(
                        "invalid OIDC callback path for security scheme {}: {error}",
                        scheme.id
                    ));
                }
            };
            let redirect_url_path_segments: Vec<PathSegment> = target
                .segments()
                .iter()
                .cloned()
                .map(|value| PathSegment::Literal { value })
                .collect();

            let callback_route = RichCompiledRoute {
                account_id: compiled_routes.account_id,
                account_email: compiled_routes.account_email.clone(),
                environment_id: compiled_routes.environment_id,
                deployment_revision: compiled_routes.deployment_revision,
                // TODO: Have some helper for synthethic vs user defined routes
                route_id: -1,
                route_match: RouteMatch::Method {
                    method: golem_common::model::agent::HttpMethod::Method(
                        golem_schema::http::HttpMethod::Get(Default::default()),
                    ),
                    trailing_slash: target.trailing_slash(),
                },
                path: redirect_url_path_segments,
                behavior: RichRouteBehaviour::OidcCallback(OidcCallbackBehaviour {
                    security_scheme: scheme.clone(),
                }),
                security: RichRouteSecurity::None,
                cors: CorsOptions {
                    allowed_patterns: Vec::new(),
                },
            };

            enriched_routes.push(callback_route);

            let SecuritySchemeLogin::AuthorizationCodePkce(config) = &scheme.login else {
                continue;
            };
            let cors = CorsOptions {
                allowed_patterns: config.origins.iter().cloned().map(OriginPattern).collect(),
            };
            for (method, path, behavior) in [
                (
                    golem_common::model::agent::HttpMethod::Method(
                        golem_schema::http::HttpMethod::Get(Default::default()),
                    ),
                    pkce_authorization_path(&scheme.id),
                    RichRouteBehaviour::OidcPkceAuthorize(OidcPkceBehaviour {
                        security_scheme: scheme.clone(),
                    }),
                ),
                (
                    golem_common::model::agent::HttpMethod::Method(
                        golem_schema::http::HttpMethod::Post(Default::default()),
                    ),
                    pkce_token_path(&scheme.id),
                    RichRouteBehaviour::OidcPkceToken(OidcPkceBehaviour {
                        security_scheme: scheme.clone(),
                    }),
                ),
            ] {
                let target = HttpRequestTarget::parse(&path)
                    .expect("generated PKCE endpoint path must be valid");
                enriched_routes.push(RichCompiledRoute {
                    account_id: compiled_routes.account_id,
                    account_email: compiled_routes.account_email.clone(),
                    environment_id: compiled_routes.environment_id,
                    deployment_revision: compiled_routes.deployment_revision,
                    route_id: -1,
                    route_match: RouteMatch::Method {
                        method,
                        trailing_slash: target.trailing_slash(),
                    },
                    path: target
                        .segments()
                        .iter()
                        .cloned()
                        .map(|value| PathSegment::Literal { value })
                        .collect(),
                    behavior,
                    security: RichRouteSecurity::None,
                    cors: cors.clone(),
                });
            }
        }

        Ok(enriched_routes)
    }
}

fn compile_route_security(
    security_schemes: &HashMap<SecuritySchemeId, Arc<SecuritySchemeDetails>>,
    security: RouteSecurity,
) -> RichRouteSecurity {
    match security {
        RouteSecurity::None => RichRouteSecurity::None,
        RouteSecurity::Unavailable => RichRouteSecurity::Unavailable,
        RouteSecurity::SessionFromHeader(inner) => RichRouteSecurity::SessionFromHeader(inner),
        RouteSecurity::SecurityScheme(inner) => {
            match security_schemes.get(&inner.security_scheme_id) {
                Some(security_scheme) => {
                    RichRouteSecurity::SecurityScheme(RichSecuritySchemeRouteSecurity {
                        security_scheme: security_scheme.clone(),
                    })
                }
                None => RichRouteSecurity::Unavailable,
            }
        }
    }
}

fn build_router(
    routes: Vec<Arc<RichCompiledRoute>>,
) -> Result<[Router<Arc<RichCompiledRoute>>; 2], ()> {
    let mut routers = [Router::new(), Router::new()];

    for route in routes {
        let RouteMatch::Method {
            method,
            trailing_slash,
        } = &route.route_match
        else {
            continue;
        };
        let method = method
            .clone()
            .try_into()
            .expect("finalized route has a valid concrete method");
        if !routers[usize::from(*trailing_slash)].add_route(method, route.path.clone(), route) {
            return Err(());
        }
    }

    Ok(routers)
}

fn validate_reserved_bindings(
    reserved: &[Arc<RichCompiledRoute>],
    typed: &[Arc<RichCompiledRoute>],
) -> Result<(), ()> {
    for (index, route) in reserved.iter().enumerate() {
        if reserved[index + 1..]
            .iter()
            .any(|other| bindings_overlap(route, other, true))
        {
            return Err(());
        }
    }

    for route in typed {
        if matches!(
            route.behavior,
            RichRouteBehaviour::CallAgent(_)
                | RichRouteBehaviour::CallTool(_)
                | RichRouteBehaviour::CreateAgent(_)
        ) && reserved
            .iter()
            .any(|reserved| bindings_overlap(reserved, route, false))
        {
            return Err(());
        }
    }

    Ok(())
}

fn bindings_overlap(
    reserved: &RichCompiledRoute,
    other: &RichCompiledRoute,
    symmetric: bool,
) -> bool {
    let (
        RouteMatch::Method {
            method: reserved_method,
            trailing_slash: reserved_slash,
        },
        RouteMatch::Method {
            method: other_method,
            trailing_slash: other_slash,
        },
    ) = (&reserved.route_match, &other.route_match)
    else {
        return false;
    };
    let Ok(reserved_method): Result<http::Method, _> = reserved_method.clone().try_into() else {
        return false;
    };
    let Ok(other_method): Result<http::Method, _> = other_method.clone().try_into() else {
        return false;
    };
    reserved_method == other_method
        && reserved_slash == other_slash
        && reserved.path.len() == other.path.len()
        && reserved
            .path
            .iter()
            .zip(&other.path)
            .all(|(reserved, other)| match (reserved, other) {
                (
                    PathSegment::Literal { value: reserved },
                    PathSegment::Literal { value: other },
                ) => reserved == other,
                (PathSegment::Variable { .. }, PathSegment::Variable { .. })
                | (PathSegment::Variable { .. }, PathSegment::Literal { .. }) => true,
                (PathSegment::Literal { .. }, PathSegment::Variable { .. }) => symmetric,
                _ => false,
            })
}

fn mount_specificity(path: &[PathSegment]) -> impl Iterator<Item = bool> + '_ {
    path.iter()
        .map(|segment| matches!(segment, PathSegment::Literal { .. }))
}

/// A domain's routing snapshot, admitted for one request by [`RouteResolver::admit_domain`].
#[derive(Clone)]
pub struct AdmittedDomainApi {
    domain: Domain,
    api: Arc<DomainHttpApi>,
}

struct DomainHttpApi {
    domain_exists: bool,
    created_at: Instant,
    reserved: [Router<Arc<RichCompiledRoute>>; 2],
    typed: [Router<Arc<RichCompiledRoute>>; 2],
    mounts: Arc<Vec<Arc<RichCompiledRoute>>>,
    openapi_inputs: Option<Arc<OpenApiInputs>>,
}

impl DomainHttpApi {
    fn select(
        &self,
        method: &http::Method,
        path: &[&str],
        trailing_slash: bool,
    ) -> Option<(&Arc<RichCompiledRoute>, Vec<String>)> {
        let index = usize::from(trailing_slash);
        self.reserved[index]
            .route(method, path)
            .or_else(|| self.typed[index].route(method, path))
            .or_else(|| {
                self.mounts.iter().find_map(|mount| {
                    if matches!(&mount.behavior, RichRouteBehaviour::Mount(mount) if matches!(mount.files, MountFileSource::Live { .. }))
                        && method != http::Method::GET
                        && method != http::Method::HEAD
                    {
                        return None;
                    }
                    if mount.path.len() > path.len() {
                        return None;
                    }
                    let mut captures = Vec::new();
                    for (pattern, segment) in mount.path.iter().zip(path) {
                        match pattern {
                            PathSegment::Literal { value } if value == segment => {}
                            PathSegment::Variable { .. } => captures.push((*segment).to_string()),
                            _ => return None,
                        }
                    }
                    Some((mount, captures))
                })
            })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::agent::HttpMethod;
    use golem_common::model::component::ComponentId;
    use golem_common::model::deployment::DeploymentRevision;
    use golem_schema::Empty;
    use golem_service_base::custom_api::{
        CompiledRoute, RequestBodySchema, RouteBehaviour, WebhookCallbackBehaviour,
    };
    use test_r::test;

    pub(in crate::custom_api) fn test_route(
        id: i32,
        path: &str,
        method: Option<&str>,
        kind: &str,
    ) -> CompiledRoute {
        use golem_common::model::agent::{AgentMode, AgentTypeName};
        use golem_common::model::component::ComponentRevision;
        use golem_common::schema::{InputSchema, OutputSchema, SchemaGraph, SchemaType};
        use golem_service_base::custom_api::{
            CallAgentBehaviour, CompiledInputSchema, CompiledOutputSchema, MountAgent,
            MountBehaviour, OpenApiSpecBehaviour, OpenApiSpecFormat,
        };
        let input = || CompiledInputSchema {
            graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
            input_schema: InputSchema::Parameters(vec![]),
        };
        let component_id = ComponentId(uuid::Uuid::nil());
        let component_revision = ComponentRevision::INITIAL;
        let agent_type = AgentTypeName(format!("agent{id}"));
        let behavior = match kind {
            "tool" => RouteBehaviour::CallTool(golem_service_base::custom_api::CallToolBehaviour {
                application_name: golem_common::model::application::ApplicationName("app".into()),
                environment_name: golem_common::model::environment::EnvironmentName("dev".into()),
                tool_name: golem_common::model::tool::ToolName::try_from("ledger").unwrap(),
                command_path: vec!["post".into()],
                input: golem_service_base::custom_api::CompiledSchema {
                    graph: SchemaGraph::empty(),
                },
                result: None,
                stderr: false,
                response_headers: vec![],
            }),
            "create-path" | "create-query" => {
                use golem_service_base::custom_api::{AgentSelection, CreateAgentBehaviour};
                let mut location = vec![PathSegment::Literal {
                    value: "agents".into(),
                }];
                let agent_selection = if kind == "create-path" {
                    location.push(PathSegment::Variable {
                        display_name: "instance".into(),
                    });
                    AgentSelection::Path { index: 0.into() }
                } else {
                    AgentSelection::Query {
                        name: "instance".into(),
                    }
                };
                RouteBehaviour::CreateAgent(CreateAgentBehaviour {
                    agent: MountAgent {
                        component_id,
                        component_revision,
                        agent_type,
                        constructor_input: input(),
                        constructor_parameters: vec![],
                        agent_selection,
                    },
                    location,
                })
            }
            "router" | "filesystem" => RouteBehaviour::Mount(MountBehaviour {
                handler: None,
                openapi_provider: None,
                files: {
                    let agent = MountAgent {
                        component_id,
                        component_revision,
                        agent_type,
                        constructor_input: input(),
                        constructor_parameters: vec![],
                        agent_selection: golem_service_base::custom_api::AgentSelection::Key,
                    };
                    if kind == "router" {
                        MountFileSource::Router {
                            agent,
                            file_index: vec![],
                        }
                    } else {
                        MountFileSource::Live { agent }
                    }
                },
                file_bindings: vec![],
                file_response_headers: vec![],
            }),
            "reserved" => RouteBehaviour::OpenApiSpec(OpenApiSpecBehaviour {
                format: OpenApiSpecFormat::Json,
                scheme: Default::default(),
            }),
            _ => RouteBehaviour::CallAgent(CallAgentBehaviour {
                route_mode: golem_service_base::custom_api::AgentRouteMode::Plain,
                base_path_variables: 0,
                durable_streams: None,
                component_id,
                component_revision,
                agent_type,
                agent_mode: AgentMode::Durable,
                constructor_input: input(),
                constructor_parameters: vec![],
                agent_selection: golem_service_base::custom_api::AgentSelection::Key,
                method_name: "run".into(),
                method_input: input(),
                body: RequestBodySchema::Unused,
                method_parameters: path
                    .split('/')
                    .filter(|segment| segment.starts_with('{'))
                    .enumerate()
                    .map(
                        |(index, _)| golem_service_base::custom_api::MethodParameter::Path {
                            path_segment_index: golem_service_base::model::SafeIndex::new(
                                index as u32,
                            ),
                            parameter_type: golem_service_base::custom_api::PathSegmentType::Str,
                        },
                    )
                    .collect(),
                expected_agent_response: CompiledOutputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    output_schema: OutputSchema::Unit,
                },
                method_description: None,
                read_only: None,
            }),
        };
        CompiledRoute {
            route_id: id,
            route_match: method
                .map(|method| RouteMatch::Method {
                    method: if method == "POST" {
                        HttpMethod::Method(golem_schema::http::HttpMethod::Post(Default::default()))
                    } else {
                        HttpMethod::Method(golem_schema::http::HttpMethod::Custom(
                            golem_schema::http::CustomHttpMethod {
                                value: method.into(),
                            },
                        ))
                    },
                    trailing_slash: path.len() > 1 && path.ends_with('/'),
                })
                .unwrap_or(RouteMatch::MountPrefix),
            path: path
                .trim_matches('/')
                .split('/')
                .filter(|s| !s.is_empty())
                .map(|segment| {
                    if let Some(name) = segment.strip_prefix("{*").and_then(|s| s.strip_suffix('}'))
                    {
                        PathSegment::CatchAll {
                            display_name: name.into(),
                        }
                    } else if let Some(name) =
                        segment.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
                    {
                        PathSegment::Variable {
                            display_name: name.into(),
                        }
                    } else {
                        PathSegment::Literal {
                            value: segment.into(),
                        }
                    }
                })
                .collect(),
            behavior,
            security: RouteSecurity::None,
            cors: CorsOptions {
                allowed_patterns: vec![],
            },
        }
    }

    #[test]
    async fn create_routes_are_exact_typed_routes_and_conflict_with_reserved_bindings() {
        for kind in ["create-path", "create-query", "tool"] {
            let resolver = test_resolver(vec![
                test_route(1, "/agents/create", Some("POST"), kind),
                test_route(2, "/agents", None, "router"),
            ]);
            for (method, path, expected) in [
                ("POST", "/agents/create", 1),
                ("GET", "/agents/create", 2),
                ("POST", "/agents/create/child", 2),
                ("POST", "/agents/create/", 2),
            ] {
                let request = poem::Request::builder()
                    .method(method.parse().unwrap())
                    .uri(path.parse().unwrap())
                    .header("host", "example.com")
                    .finish();
                let selected = resolver.resolve_matching_route(&request).await.unwrap();
                assert_eq!(selected.route.route_id, expected, "{kind}: {method} {path}");
                assert!(selected.captured_path_parameters.is_empty());
            }
            let resolver = test_resolver(vec![
                test_route(1, "/agents/create", Some("POST"), kind),
                test_route(2, "/agents/create", Some("POST"), "reserved"),
            ]);
            assert!(
                resolver
                    .get_or_build_domain_api(&Domain("example.com".into()))
                    .await
                    .is_err()
            );
        }
    }

    #[test]
    async fn malformed_create_snapshots_are_rejected_before_admission() {
        use golem_service_base::custom_api::AgentSelection;
        for case in [
            "get",
            "prefix",
            "capture",
            "catch-all",
            "key",
            "fresh",
            "index",
            "empty-query",
            "location-catch-all",
            "extra-location-capture",
        ] {
            let kind = if case == "empty-query" {
                "create-query"
            } else {
                "create-path"
            };
            let mut route = test_route(1, "/agents/create", Some("POST"), kind);
            let RouteBehaviour::CreateAgent(create) = &mut route.behavior else {
                unreachable!()
            };
            match case {
                "get" => {
                    route.route_match =
                        HttpMethod::Method(golem_schema::http::HttpMethod::Get(Default::default()))
                            .into()
                }
                "prefix" => route.route_match = RouteMatch::MountPrefix,
                "capture" => route.path.push(PathSegment::Variable {
                    display_name: "id".into(),
                }),
                "catch-all" => route.path.push(PathSegment::CatchAll {
                    display_name: "all".into(),
                }),
                "key" => create.agent.agent_selection = AgentSelection::Key,
                "fresh" => create.agent.agent_selection = AgentSelection::Fresh,
                "index" => create.agent.agent_selection = AgentSelection::Path { index: 1.into() },
                "empty-query" => {
                    create.agent.agent_selection = AgentSelection::Query { name: "".into() }
                }
                "location-catch-all" => {
                    create.location[1] = PathSegment::CatchAll {
                        display_name: "all".into(),
                    }
                }
                "extra-location-capture" => create.location.push(PathSegment::Variable {
                    display_name: "extra".into(),
                }),
                _ => unreachable!(),
            }
            let resolver = test_resolver(vec![route]);
            assert!(
                resolver
                    .get_or_build_domain_api(&Domain("example.com".into()))
                    .await
                    .is_err(),
                "{case}"
            );
        }
    }

    struct ControlledLookup {
        calls: tokio::sync::mpsc::UnboundedSender<
            tokio::sync::oneshot::Sender<Result<CompiledRoutes, ApiDefinitionLookupError>>,
        >,
    }

    #[test]
    async fn openapi_snapshot_uses_deployment_origin_and_retains_shared_inputs() {
        use golem_common::model::http_api_deployment::HttpApiDeploymentScheme;
        for (scheme, expected) in [
            (HttpApiDeploymentScheme::Http, "http://example.com:9006"),
            (HttpApiDeploymentScheme::Https, "https://example.com:9006"),
        ] {
            let mut route = test_route(1, "/openapi.json", Some("GET"), "reserved");
            let RouteBehaviour::OpenApiSpec(behavior) = &mut route.behavior else {
                unreachable!()
            };
            behavior.scheme = scheme;
            let domain = Domain("example.com:9006".into());
            let mut compiled = LiteralLookup(vec![]).get(&domain).await.unwrap();
            compiled.routes = vec![route, test_route(2, "/mount", None, "router")];
            let api = RouteResolver::fetch_and_build_domain_api(
                Arc::new(RoutesLookup(std::sync::Mutex::new(Some(compiled)))),
                &domain,
            )
            .await
            .unwrap();
            let inputs = api.openapi_inputs.unwrap();
            assert_eq!(inputs.public_origin, expected);
            assert_eq!(
                inputs.generated_contribution().unwrap()["servers"],
                serde_json::json!([{"url": expected}])
            );
            assert_eq!(inputs.routes.len(), 2);
            assert!(Arc::ptr_eq(&inputs.routes[1], &api.mounts[0]));
        }
    }

    #[test]
    async fn openapi_key_changes_with_document_inputs() {
        use golem_service_base::custom_api::SessionFromHeaderRouteSecurity;

        async fn key(compiled: CompiledRoutes, domain: &str) -> OpenApiKey {
            RouteResolver::fetch_and_build_domain_api(
                Arc::new(RoutesLookup(std::sync::Mutex::new(Some(compiled)))),
                &Domain(domain.into()),
            )
            .await
            .unwrap()
            .openapi_inputs
            .unwrap()
            .key
            .clone()
        }

        fn routes() -> CompiledRoutes {
            let mut routes = crate::custom_api::openapi::test_support::provider_routes(1);
            routes.push(test_route(2, "/call", Some("GET"), "call"));
            CompiledRoutes {
                account_id: AccountId(uuid::Uuid::nil()),
                account_email: AccountEmail::new("test@example.com"),
                environment_id: EnvironmentId(uuid::Uuid::nil()),
                deployment_revision: DeploymentRevision::INITIAL,
                security_schemes: HashMap::new(),
                routes,
            }
        }

        let baseline = key(routes(), "example.com").await;
        assert_eq!(baseline, key(routes(), "example.com").await);
        assert_ne!(baseline, key(routes(), "other.example.com").await);

        let mut changed_deployment = routes();
        changed_deployment.deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
        assert_ne!(baseline, key(changed_deployment, "example.com").await);

        let mut changed_provider = routes();
        let RouteBehaviour::Mount(provider) = &mut changed_provider.routes[1].behavior else {
            unreachable!()
        };
        let golem_service_base::custom_api::MountTarget::AgentMethod(target) =
            provider.openapi_provider.as_mut().unwrap();
        target.method.method_name = "describe-v2".into();
        assert_ne!(baseline, key(changed_provider, "example.com").await);

        let mut changed_call = routes();
        let RouteBehaviour::CallAgent(call) = &mut changed_call.routes[2].behavior else {
            unreachable!()
        };
        call.method_description = Some("changed description".into());
        assert_ne!(baseline, key(changed_call, "example.com").await);

        let mut changed_security = routes();
        changed_security.routes[1].security =
            RouteSecurity::SessionFromHeader(SessionFromHeaderRouteSecurity {
                header_name: "x-session".into(),
            });
        assert_ne!(baseline, key(changed_security, "example.com").await);
    }

    #[async_trait::async_trait]
    impl HttpApiDefinitionsLookup for ControlledLookup {
        async fn get(&self, _: &Domain) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.calls.send(tx).unwrap();
            rx.await.unwrap()
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cache_invalidation_fences_pending_negative_and_obsolete_fills() {
        for invalidation in 0..3 {
            let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
            let resolver = Arc::new(RouteResolver::new(
                &RouteResolverConfig::default(),
                Arc::new(ControlledLookup { calls: tx }),
            ));
            let domain = Domain("example.com".into());
            let old_request = {
                let resolver = resolver.clone();
                let domain = domain.clone();
                tokio::spawn(async move { resolver.get_or_build_domain_api(&domain).await })
            };
            let old_fill = calls.recv().await.unwrap();
            match invalidation {
                0 => resolver.invalidate_domain(&domain).await,
                1 => {
                    resolver
                        .invalidate_domains_for_environment(EnvironmentId::new())
                        .await
                }
                _ => resolver.clear_all().await,
            }
            let new_request = {
                let resolver = resolver.clone();
                let domain = domain.clone();
                tokio::spawn(async move { resolver.get_or_build_domain_api(&domain).await })
            };
            let new_fill = calls.recv().await.unwrap();
            new_fill
                .send(LiteralLookup(vec![]).get(&domain).await)
                .unwrap();
            let current = new_request.await.unwrap().unwrap();
            old_fill
                .send(Err(ApiDefinitionLookupError::UnknownSite(domain.clone())))
                .unwrap();
            let retried = old_request.await.unwrap().unwrap();
            assert!(current.domain_exists);
            assert!(Arc::ptr_eq(&current, &retried));
            assert!(Arc::ptr_eq(
                &current,
                &resolver.get_or_build_domain_api(&domain).await.unwrap()
            ));
            assert!(calls.try_recv().is_err());
            resolver.clear_all().await;
            assert!(
                current.domain_exists,
                "invalidation must not mutate admitted snapshots"
            );
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cache_fill_survives_owner_cancellation_and_invalidates_cached_absence() {
        let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let resolver = Arc::new(RouteResolver::new(
            &RouteResolverConfig::default(),
            Arc::new(ControlledLookup { calls: tx }),
        ));
        let domain = Domain("example.com".into());
        let owner = {
            let resolver = resolver.clone();
            let domain = domain.clone();
            tokio::spawn(async move { resolver.get_or_build_domain_api(&domain).await })
        };
        let fill = calls.recv().await.unwrap();
        owner.abort();
        assert!(matches!(owner.await, Err(error) if error.is_cancelled()));
        fill.send(Err(ApiDefinitionLookupError::UnknownSite(domain.clone())))
            .unwrap();
        let absent = resolver.get_or_build_domain_api(&domain).await.unwrap();
        assert!(!absent.domain_exists);
        assert!(
            calls.try_recv().is_err(),
            "waiters share the surviving fill"
        );
        resolver.invalidate_domain(&domain).await;
        let next = {
            let resolver = resolver.clone();
            let domain = domain.clone();
            tokio::spawn(async move { resolver.get_or_build_domain_api(&domain).await })
        };
        calls
            .recv()
            .await
            .unwrap()
            .send(LiteralLookup(vec![]).get(&domain).await)
            .unwrap();
        assert!(next.await.unwrap().unwrap().domain_exists);
        assert!(!absent.domain_exists);
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cache_invalidation_storm_fails_after_bounded_retries() {
        let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let resolver = Arc::new(RouteResolver::new(
            &RouteResolverConfig::default(),
            Arc::new(ControlledLookup { calls: tx }),
        ));
        let request = {
            let resolver = resolver.clone();
            tokio::spawn(async move {
                resolver
                    .get_or_build_domain_api(&Domain("example.com".into()))
                    .await
            })
        };
        for _ in 0..3 {
            let fill = calls.recv().await.unwrap();
            resolver.clear_all().await;
            fill.send(Err(ApiDefinitionLookupError::UnknownSite(Domain(
                "example.com".into(),
            ))))
            .unwrap();
        }
        assert!(matches!(
            request.await.unwrap(),
            Err(RouteResolverError::CouldNotBuildRouter)
        ));
        assert!(calls.try_recv().is_err());
    }

    #[test]
    fn cache_max_age_expires_hot_entries_and_disabled_cache_never_retains_entries() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::pause();
                let resolver = RouteResolver::new(
                    &RouteResolverConfig::default(),
                    Arc::new(LiteralLookup(vec![])),
                );
                let domain = Domain("example.com".into());
                let initial = resolver.get_or_build_domain_api(&domain).await.unwrap();
                for _ in 0..9 {
                    tokio::time::advance(Duration::from_secs(60)).await;
                    assert!(Arc::ptr_eq(
                        &initial,
                        &resolver.get_or_build_domain_api(&domain).await.unwrap()
                    ));
                }
                tokio::time::advance(Duration::from_secs(60)).await;
                assert!(!Arc::ptr_eq(
                    &initial,
                    &resolver.get_or_build_domain_api(&domain).await.unwrap()
                ));
                for config in [
                    RouteResolverConfig {
                        router_cache_max_capacity: 0,
                        ..Default::default()
                    },
                    RouteResolverConfig {
                        router_cache_ttl: Duration::ZERO,
                        ..Default::default()
                    },
                ] {
                    let resolver = RouteResolver::new(&config, Arc::new(LiteralLookup(vec![])));
                    assert!(resolver.domain_api_cache.is_none());
                    let first = resolver.get_or_build_domain_api(&domain).await.unwrap();
                    let second = resolver.get_or_build_domain_api(&domain).await.unwrap();
                    assert!(!Arc::ptr_eq(&first, &second));
                }
            });
    }

    struct RoutesLookup(std::sync::Mutex<Option<CompiledRoutes>>);

    #[async_trait::async_trait]
    impl HttpApiDefinitionsLookup for RoutesLookup {
        async fn get(&self, _: &Domain) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
            Ok(self.0.lock().unwrap().take().unwrap())
        }
    }

    pub(in crate::custom_api) fn test_resolver(routes: Vec<CompiledRoute>) -> RouteResolver {
        RouteResolver::new(
            &RouteResolverConfig::default(),
            Arc::new(RoutesLookup(std::sync::Mutex::new(Some(CompiledRoutes {
                account_id: AccountId(uuid::Uuid::nil()),
                account_email: AccountEmail::new("test@example.com"),
                environment_id: EnvironmentId(uuid::Uuid::nil()),
                deployment_revision: DeploymentRevision::INITIAL,
                security_schemes: HashMap::new(),
                routes,
            })))),
        )
    }

    #[test]
    async fn shared_route_selection_corpus() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
        ))
        .unwrap();
        for (id, expected) in [
            ("route-typed-404-terminal", Some(0)),
            ("route-concrete-method-only", Some(100)),
            ("route-literal-dead-end", Some(1)),
            ("route-root-empty-suffix", Some(100)),
            ("route-mount-root-trailing-slash", Some(100)),
            ("route-prefix-not-segment", None),
            ("route-child-exhaustion-no-parent", Some(101)),
            ("route-live-post-ineligible", Some(100)),
            ("route-plain-options-any", Some(100)),
            ("route-reserved-openapi", Some(200)),
            ("route-typed-parameter-before-literal-mount", Some(0)),
            ("route-typed-trailing-slash-distinct", Some(1)),
        ] {
            let case = corpus["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["id"] == id)
                .unwrap();
            let input = &case["input"];
            let mut routes = Vec::new();
            for (key, base, kind) in [
                ("typed", 0, "typed"),
                ("mounts", 100, "router"),
                ("reserved", 200, "reserved"),
            ] {
                if let Some(entries) = input[key].as_array() {
                    for (index, entry) in entries.iter().enumerate() {
                        routes.push(test_route(
                            base + index as i32,
                            entry["path"].as_str().unwrap(),
                            entry["method"].as_str(),
                            entry["kind"].as_str().unwrap_or(kind),
                        ));
                    }
                }
            }
            // Input order must not determine specificity.
            routes.reverse();
            let resolver = test_resolver(routes);
            let request = poem::Request::builder()
                .uri(input["target"].as_str().unwrap().parse().unwrap())
                .method(input["method"].as_str().unwrap().parse().unwrap())
                .header("host", "example.com")
                .finish();
            let result = resolver.resolve_matching_route(&request).await;
            assert_eq!(
                result.as_ref().ok().map(|r| r.route.route_id),
                expected,
                "{id}"
            );
            if id == "route-literal-dead-end" || id == "route-typed-parameter-before-literal-mount"
            {
                assert_eq!(
                    result.unwrap().captured_path_parameters,
                    vec!["fixed"],
                    "{id}"
                );
            }
        }
    }

    #[test]
    async fn literal_mount_precedes_longer_parameter_mount_and_reserved_precedes_typed() {
        let resolver = test_resolver(vec![
            test_route(1, "/a/{id}/tail", None, "filesystem"),
            test_route(2, "/a/fixed", None, "router"),
            test_route(3, "/{*all}", Some("GET"), "typed"),
            test_route(4, "/openapi.json", Some("GET"), "reserved"),
        ]);
        for (method, path, expected) in [
            ("HEAD", "/a/fixed/tail/file", 2),
            ("GET", "/openapi.json", 4),
            ("GET", "/a/fixed/tail/file", 3),
            ("HEAD", "/a/other/tail/file", 1),
        ] {
            let request = poem::Request::builder()
                .uri(path.parse().unwrap())
                .method(method.parse().unwrap())
                .header("host", "example.com")
                .finish();
            let result = resolver.resolve_matching_route(&request).await.unwrap();
            assert_eq!(result.route.route_id, expected);
            if expected == 1 {
                assert_eq!(result.captured_path_parameters, vec!["other"]);
            }
        }
    }

    #[test]
    async fn oidc_callback_uses_shared_decoding_and_trailing_flag() {
        use golem_common::model::security_scheme::{Provider, SecuritySchemeName};
        for (raw, segments, trailing) in [
            ("/", vec![], false),
            ("/sign%20in/%252f/", vec!["sign in", "%2f"], true),
        ] {
            let scheme = SecuritySchemeDetails {
                id: SecuritySchemeId::new(),
                revision: golem_common::model::security_scheme::SecuritySchemeRevision::INITIAL,
                name: SecuritySchemeName("test".into()),
                provider_type: Provider::Google(Empty {}),
                client_id: openidconnect::ClientId::new("test".into()),
                client_secret: openidconnect::ClientSecret::new("test".into()),
                redirect_url: openidconnect::RedirectUrl::new(format!("https://example.com{raw}"))
                    .unwrap(),
                scopes: vec![],
                login: golem_common::model::security_scheme::SecuritySchemeLogin::Cookie(Empty {}),
            };
            let compiled = CompiledRoutes {
                account_id: AccountId(uuid::Uuid::nil()),
                account_email: AccountEmail::new("test@example.com"),
                environment_id: EnvironmentId(uuid::Uuid::nil()),
                deployment_revision: DeploymentRevision::INITIAL,
                security_schemes: HashMap::from([(scheme.id, scheme)]),
                routes: vec![test_route(5, "/health", Some("GET"), "typed")],
            };
            let routers = build_router(
                RouteResolver::finalize_routes(compiled, &Domain("example.com".into()))
                    .await
                    .unwrap()
                    .into_iter()
                    .map(Arc::new)
                    .collect(),
            )
            .unwrap();
            assert_eq!(
                routers[0]
                    .route(&http::Method::GET, &["health"])
                    .unwrap()
                    .0
                    .route_id,
                5
            );
            assert!(routers[0].route(&http::Method::HEAD, &["health"]).is_none());
            assert!(
                routers[usize::from(trailing)]
                    .route(&http::Method::GET, &segments)
                    .is_some()
            );
            assert!(
                routers[usize::from(!trailing)]
                    .route(&http::Method::GET, &segments)
                    .is_none()
            );
        }
    }

    fn pkce_scheme(id: SecuritySchemeId, callback: &str, origin: &str) -> SecuritySchemeDetails {
        SecuritySchemeDetails {
            id,
            revision: golem_common::model::security_scheme::SecuritySchemeRevision::INITIAL,
            name: golem_common::model::security_scheme::SecuritySchemeName(id.to_string()),
            provider_type: golem_common::model::security_scheme::Provider::Google(Empty {}),
            client_id: openidconnect::ClientId::new("test".into()),
            client_secret: openidconnect::ClientSecret::new("test".into()),
            redirect_url: openidconnect::RedirectUrl::new(callback.into()).unwrap(),
            scopes: vec![],
            login: golem_common::model::security_scheme::SecuritySchemeLogin::AuthorizationCodePkce(
                golem_common::model::security_scheme::AuthorizationCodePkceConfig {
                    redirect_uris: vec![format!("{origin}/callback")],
                    origins: vec![origin.into()],
                },
            ),
        }
    }

    #[test]
    async fn pkce_routes_select_scheme_method_and_cors_policy() {
        let first = pkce_scheme(
            SecuritySchemeId::new(),
            "https://api.example/oidc/first",
            "https://first.example",
        );
        let second = pkce_scheme(
            SecuritySchemeId::new(),
            "https://api.example/oidc/second",
            "https://second.example",
        );
        let compiled = CompiledRoutes {
            account_id: AccountId(uuid::Uuid::nil()),
            account_email: AccountEmail::new("test@example.com"),
            environment_id: EnvironmentId(uuid::Uuid::nil()),
            deployment_revision: DeploymentRevision::INITIAL,
            security_schemes: HashMap::from([(first.id, first.clone()), (second.id, second)]),
            routes: vec![test_route(1, "/openapi.json", Some("GET"), "reserved")],
        };
        let resolver = RouteResolver::new(
            &RouteResolverConfig::default(),
            Arc::new(RoutesLookup(std::sync::Mutex::new(Some(compiled)))),
        );

        for (path, method, authorize) in [
            (pkce_authorization_path(&first.id), http::Method::GET, true),
            (pkce_token_path(&first.id), http::Method::POST, false),
        ] {
            let request = poem::Request::builder()
                .uri(path.parse().unwrap())
                .method(method.clone())
                .header("host", "api.example")
                .finish();
            let selected = resolver.resolve_matching_route(&request).await.unwrap();
            let behavior = match &selected.route.behavior {
                RichRouteBehaviour::OidcPkceAuthorize(behavior) if authorize => behavior,
                RichRouteBehaviour::OidcPkceToken(behavior) if !authorize => behavior,
                other => panic!("unexpected behavior: {other:?}"),
            };
            assert_eq!(behavior.security_scheme.id, first.id);
            assert_eq!(
                selected.route.cors.allowed_patterns,
                vec![OriginPattern("https://first.example".into())]
            );
            assert!(
                resolver
                    .resolve_matching_route_for_method(&request, &method)
                    .await
                    .is_ok(),
                "preflight method projection selects the same scheme route"
            );
            let wrong_method = if method == http::Method::GET {
                http::Method::POST
            } else {
                http::Method::GET
            };
            assert!(matches!(
                resolver
                    .resolve_matching_route_for_method(&request, &wrong_method)
                    .await,
                Err(RouteResolverError::NoMatchingRoute)
            ));

            let mut preflight = poem::Request::builder()
                .uri(path.parse().unwrap())
                .method(http::Method::OPTIONS)
                .header("host", "api.example")
                .header(http::header::ORIGIN, "https://first.example")
                .header(http::header::ACCESS_CONTROL_REQUEST_METHOD, method.as_str());
            if !authorize {
                preflight =
                    preflight.header(http::header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type");
            }
            let preflight = preflight.finish();
            let response =
                crate::custom_api::request_handler::handle_preflight(&resolver, preflight)
                    .await
                    .unwrap();
            assert_eq!(response.status(), http::StatusCode::NO_CONTENT);
            assert_eq!(
                response.headers()[http::header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "https://first.example"
            );
            assert_eq!(
                response.headers()[http::header::VARY],
                "Origin, Access-Control-Request-Method, Access-Control-Request-Headers"
            );

            for (origin, requested_method) in [
                ("https://denied.example", method.as_str()),
                ("https://first.example", wrong_method.as_str()),
            ] {
                let denied = poem::Request::builder()
                    .uri(path.parse().unwrap())
                    .method(http::Method::OPTIONS)
                    .header("host", "api.example")
                    .header(http::header::ORIGIN, origin)
                    .header(
                        http::header::ACCESS_CONTROL_REQUEST_METHOD,
                        requested_method,
                    )
                    .finish();
                let response =
                    crate::custom_api::request_handler::handle_preflight(&resolver, denied)
                        .await
                        .unwrap();
                assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
                assert_eq!(
                    response.headers()[http::header::VARY],
                    "Origin, Access-Control-Request-Method, Access-Control-Request-Headers"
                );
            }
        }

        let request = poem::Request::builder()
            .uri(pkce_authorization_path(&first.id).parse().unwrap())
            .method(http::Method::GET)
            .header("host", "api.example")
            .finish();
        let selected = resolver.resolve_matching_route(&request).await.unwrap();
        let deployed = selected
            .openapi_inputs
            .unwrap()
            .generated_contribution()
            .unwrap();
        assert!(
            deployed["paths"]
                .get(pkce_authorization_path(&first.id))
                .is_none()
        );
        assert!(deployed["paths"].get(pkce_token_path(&first.id)).is_none());
    }

    #[test]
    async fn conflicting_or_invalid_security_routes_fail_closed() {
        let first = pkce_scheme(
            SecuritySchemeId::new(),
            "https://api.example/callback",
            "https://frontend.example",
        );
        let mut second = pkce_scheme(
            SecuritySchemeId::new(),
            "https://api.example/callback",
            "https://other.example",
        );
        let base = CompiledRoutes {
            account_id: AccountId(uuid::Uuid::nil()),
            account_email: AccountEmail::new("test@example.com"),
            environment_id: EnvironmentId(uuid::Uuid::nil()),
            deployment_revision: DeploymentRevision::INITIAL,
            security_schemes: HashMap::from([
                (first.id, first.clone()),
                (second.id, second.clone()),
            ]),
            routes: vec![],
        };
        assert!(
            RouteResolver::finalize_routes(base, &Domain("api.example".into()))
                .await
                .is_ok()
        );

        let callback_conflict = CompiledRoutes {
            account_id: AccountId(uuid::Uuid::nil()),
            account_email: AccountEmail::new("test@example.com"),
            environment_id: EnvironmentId(uuid::Uuid::nil()),
            deployment_revision: DeploymentRevision::INITIAL,
            security_schemes: HashMap::from([
                (first.id, first.clone()),
                (second.id, second.clone()),
            ]),
            routes: vec![],
        };
        assert!(
            RouteResolver::fetch_and_build_domain_api(
                Arc::new(RoutesLookup(std::sync::Mutex::new(Some(callback_conflict)))),
                &Domain("api.example".into()),
            )
            .await
            .is_err()
        );

        second.redirect_url =
            openidconnect::RedirectUrl::new("https://api.example/bad%2fpath".into()).unwrap();
        let invalid_callback = CompiledRoutes {
            account_id: AccountId(uuid::Uuid::nil()),
            account_email: AccountEmail::new("test@example.com"),
            environment_id: EnvironmentId(uuid::Uuid::nil()),
            deployment_revision: DeploymentRevision::INITIAL,
            security_schemes: HashMap::from([(second.id, second)]),
            routes: vec![],
        };
        assert!(
            RouteResolver::finalize_routes(invalid_callback, &Domain("api.example".into()))
                .await
                .is_err()
        );

        let origin_mismatch = CompiledRoutes {
            account_id: AccountId(uuid::Uuid::nil()),
            account_email: AccountEmail::new("test@example.com"),
            environment_id: EnvironmentId(uuid::Uuid::nil()),
            deployment_revision: DeploymentRevision::INITIAL,
            security_schemes: HashMap::from([(
                first.id,
                pkce_scheme(
                    first.id,
                    "https://other-api.example/callback",
                    "https://frontend.example",
                ),
            )]),
            routes: vec![],
        };
        assert!(
            RouteResolver::finalize_routes(origin_mismatch, &Domain("api.example".into()))
                .await
                .is_err()
        );

        for (path, method) in [
            (pkce_authorization_path(&first.id), "GET"),
            (pkce_token_path(&first.id), "POST"),
            (first.redirect_url.url().path().to_string(), "GET"),
        ] {
            let app_conflict = CompiledRoutes {
                account_id: AccountId(uuid::Uuid::nil()),
                account_email: AccountEmail::new("test@example.com"),
                environment_id: EnvironmentId(uuid::Uuid::nil()),
                deployment_revision: DeploymentRevision::INITIAL,
                security_schemes: HashMap::from([(first.id, first.clone())]),
                routes: vec![test_route(1, &path, Some(method), "typed")],
            };
            assert!(
                RouteResolver::fetch_and_build_domain_api(
                    Arc::new(RoutesLookup(std::sync::Mutex::new(Some(app_conflict)))),
                    &Domain("api.example".into()),
                )
                .await
                .is_err(),
                "expected conflict for {method} {path}"
            );
        }

        let variable_reserved_conflict = CompiledRoutes {
            account_id: AccountId(uuid::Uuid::nil()),
            account_email: AccountEmail::new("test@example.com"),
            environment_id: EnvironmentId(uuid::Uuid::nil()),
            deployment_revision: DeploymentRevision::INITIAL,
            security_schemes: HashMap::from([(first.id, first)]),
            routes: vec![test_route(1, "/{reserved}", Some("GET"), "reserved")],
        };
        assert!(
            RouteResolver::fetch_and_build_domain_api(
                Arc::new(RoutesLookup(std::sync::Mutex::new(Some(
                    variable_reserved_conflict,
                )))),
                &Domain("api.example".into()),
            )
            .await
            .is_err()
        );
    }

    struct ChangingSecurityLookup(std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    #[golem_async_trait::region_simple]
    impl HttpApiDefinitionsLookup for ChangingSecurityLookup {
        async fn get(&self, domain: &Domain) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
            let mut routes = LiteralLookup(vec!["protected".into()]).get(domain).await?;
            let id = SecuritySchemeId(uuid::Uuid::nil());
            routes.routes[0].security = RouteSecurity::SecurityScheme(
                golem_service_base::custom_api::SecuritySchemeRouteSecurity {
                    security_scheme_id: id,
                },
            );
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                routes.security_schemes.insert(
                    id,
                    SecuritySchemeDetails {
                        id,
                        revision:
                            golem_common::model::security_scheme::SecuritySchemeRevision::INITIAL,
                        name: golem_common::model::security_scheme::SecuritySchemeName(
                            "current".into(),
                        ),
                        provider_type: golem_common::model::security_scheme::Provider::Google(
                            Empty {},
                        ),
                        client_id: openidconnect::ClientId::new("test".into()),
                        client_secret: openidconnect::ClientSecret::new("test".into()),
                        redirect_url: openidconnect::RedirectUrl::new(
                            "https://example.com/callback".into(),
                        )
                        .unwrap(),
                        scopes: vec![],
                        login: golem_common::model::security_scheme::SecuritySchemeLogin::Cookie(
                            Empty {},
                        ),
                    },
                );
            }
            Ok(routes)
        }
    }

    #[test]
    async fn security_invalidation_reloads_current_policy_without_changing_selected_route() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let lookup = Arc::new(ChangingSecurityLookup(AtomicBool::new(false)));
        let resolver = RouteResolver::new(&RouteResolverConfig::default(), lookup.clone());
        for available in [false, true, false] {
            lookup.0.store(available, Ordering::SeqCst);
            resolver
                .invalidate_domains_for_environment(EnvironmentId(uuid::Uuid::nil()))
                .await;
            let request = poem::Request::builder()
                .uri("/protected".parse().unwrap())
                .header("host", "example.com")
                .finish();
            let route = resolver.resolve_matching_route(&request).await.unwrap();
            assert_eq!(route.route.route_id, 7);
            assert_eq!(
                matches!(route.route.security, RichRouteSecurity::SecurityScheme(_)),
                available
            );
            assert_eq!(
                matches!(route.route.security, RichRouteSecurity::Unavailable),
                !available
            );
        }
    }

    struct LiteralLookup(Vec<String>);

    #[async_trait::async_trait]
    impl HttpApiDefinitionsLookup for LiteralLookup {
        async fn get(&self, _: &Domain) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
            Ok(CompiledRoutes {
                account_id: AccountId(uuid::Uuid::nil()),
                account_email: AccountEmail::new("test@example.com"),
                environment_id: EnvironmentId(uuid::Uuid::nil()),
                deployment_revision: DeploymentRevision::INITIAL,
                security_schemes: HashMap::new(),
                routes: vec![CompiledRoute {
                    route_id: 7,
                    route_match: HttpMethod::Method(golem_schema::http::HttpMethod::Get(
                        Default::default(),
                    ))
                    .into(),
                    path: self
                        .0
                        .iter()
                        .cloned()
                        .map(|value| PathSegment::Literal { value })
                        .collect(),
                    behavior: RouteBehaviour::WebhookCallback(WebhookCallbackBehaviour {
                        component_id: ComponentId(uuid::Uuid::nil()),
                    }),
                    security: RouteSecurity::None,
                    cors: CorsOptions {
                        allowed_patterns: vec![],
                    },
                }],
            })
        }
    }

    struct UnexpectedLookup;

    #[async_trait::async_trait]
    impl HttpApiDefinitionsLookup for UnexpectedLookup {
        async fn get(&self, _: &Domain) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
            panic!("Unsafe paths must be rejected before deployment lookup");
        }
    }

    #[test]
    async fn unsafe_paths_are_terminal_before_deployment_lookup() {
        let resolver =
            RouteResolver::new(&RouteResolverConfig::default(), Arc::new(UnexpectedLookup));
        for target in [
            "//",
            "/a//b",
            "/a%2Fb",
            "/a/%2e%2e",
            "/%ff",
            "/%zz",
            "/%00",
            "/a|b",
            "/[1]",
            "/{name}",
            "/a\\b",
            "/café",
        ] {
            let request = poem::Request::builder()
                .uri(target.parse().unwrap())
                .header("host", "example.com")
                .finish();
            assert!(
                matches!(
                    resolver.resolve_matching_route(&request).await,
                    Err(RouteResolverError::MalformedPath(_))
                ),
                "{target}"
            );
        }
    }

    #[test]
    async fn resolved_target_preserves_raw_path_and_decoded_boundaries() {
        for (target, expected_segments, expected_query, trailing_slash) in [
            ("/", vec![], None, false),
            ("/a?", vec!["a"], Some(""), false),
            (
                "/a%20b/%252f?x=+&x=%2f",
                vec!["a b", "%2f"],
                Some("x=+&x=%2f"),
                false,
            ),
        ] {
            let resolver = RouteResolver::new(
                &RouteResolverConfig::default(),
                Arc::new(LiteralLookup(
                    expected_segments.iter().map(|s| s.to_string()).collect(),
                )),
            );
            let request = poem::Request::builder()
                .uri(target.parse().unwrap())
                .header("host", "example.com")
                .finish();
            let resolved = resolver.resolve_matching_route(&request).await.unwrap();
            assert_eq!(resolved.route.route_id, 7, "{target}");
            assert_eq!(
                resolved.request_target.path(),
                target.split('?').next().unwrap()
            );
            assert_eq!(resolved.request_target.query(), expected_query);
            assert_eq!(resolved.request_target.segments(), expected_segments);
            assert_eq!(resolved.request_target.trailing_slash(), trailing_slash);
        }
    }

    fn request_from_peer(
        headers: &[(&str, &str)],
        peer: std::net::IpAddr,
        version: http::Version,
        uri: &str,
        scheme: &'static str,
    ) -> poem::Request {
        let mut builder = http::Request::builder().uri(uri).version(version);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let (parts, _) = builder.body(()).unwrap().into_parts();
        let parts = poem::RequestParts::from((
            parts,
            poem::web::LocalAddr(poem::Addr::socket(([127, 0, 0, 1], 9006).into())),
            poem::web::RemoteAddr(poem::Addr::socket((peer, 1234).into())),
            scheme.parse::<http::uri::Scheme>().unwrap(),
        ));
        poem::Request::from_parts(parts, poem::Body::empty())
    }

    #[test]
    async fn canonical_origin_policy_is_enforced_through_route_resolution() {
        let trusted: std::net::IpAddr = "10.0.0.1".parse().unwrap();
        let untrusted: std::net::IpAddr = "10.0.1.2".parse().unwrap();
        let config = RouteResolverConfig {
            trusted_ingress_addresses: vec!["10.0.0.0/24".parse().unwrap()],
            ..Default::default()
        };
        let cases = [
            (
                "untrusted-forwarding-ignored",
                untrusted,
                vec![
                    ("host", "Direct.EXAMPLE:8080"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "public.example"),
                ],
                http::Version::HTTP_11,
                "/",
                Ok(("http", "direct.example:8080")),
            ),
            (
                "trusted-forwarding",
                trusted,
                vec![
                    ("host", "internal"),
                    ("x-forwarded-proto", "HTTPS"),
                    ("x-forwarded-host", "Public.EXAMPLE:443"),
                ],
                http::Version::HTTP_11,
                "/",
                Ok(("https", "public.example:443")),
            ),
            (
                "equivalent-ipv6-host",
                untrusted,
                vec![("host", "[0:0::1]:8080")],
                http::Version::HTTP_11,
                "/",
                Ok(("http", "[::1]:8080")),
            ),
            (
                "trusted-forwarding-equivalent-ipv6-host",
                trusted,
                vec![
                    ("host", "internal"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "[2001:DB8:0::1]"),
                ],
                http::Version::HTTP_11,
                "/",
                Ok(("https", "[2001:db8::1]")),
            ),
            (
                "trusted-forwarding-through-dual-stack-listener",
                std::net::IpAddr::V6(std::net::Ipv4Addr::new(10, 0, 0, 1).to_ipv6_mapped()),
                vec![
                    ("host", "internal"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "public.example"),
                ],
                http::Version::HTTP_11,
                "/",
                Ok(("https", "public.example")),
            ),
            (
                "trusted-partial-forwarding",
                trusted,
                vec![("host", "internal"), ("x-forwarded-proto", "https")],
                http::Version::HTTP_11,
                "/",
                Err(()),
            ),
            (
                "trusted-forwarding-chain",
                trusted,
                vec![
                    ("host", "internal"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "public.example, proxy"),
                ],
                http::Version::HTTP_11,
                "/",
                Err(()),
            ),
            (
                "duplicate-host",
                untrusted,
                vec![("host", "one.example"), ("host", "two.example")],
                http::Version::HTTP_11,
                "/",
                Err(()),
            ),
            (
                "h2-authority-host-conflict",
                untrusted,
                vec![("host", "other.example")],
                http::Version::HTTP_2,
                "https://example.com/",
                Err(()),
            ),
        ];
        for (name, peer, headers, version, uri, expected) in cases {
            let resolver = RouteResolver::new(&config, Arc::new(LiteralLookup(Vec::new())));
            let request = request_from_peer(&headers, peer, version, uri, "http");
            let result = resolver.resolve_matching_route(&request).await;
            match expected {
                Ok((scheme, authority)) => {
                    let resolved = result.unwrap_or_else(|error| panic!("{name}: {error}"));
                    assert_eq!(resolved.public_scheme, scheme, "{name}");
                    assert_eq!(resolved.public_authority, authority, "{name}");
                    assert_eq!(resolved.domain.0, authority, "{name}");
                }
                Err(()) => assert!(
                    matches!(
                        result,
                        Err(RouteResolverError::CouldNotGetDomainFromRequest(_))
                    ),
                    "{name}"
                ),
            }
        }
    }

    #[test]
    async fn oidc_return_uri_is_https_for_a_peer_in_a_trusted_range() {
        let config = RouteResolverConfig {
            trusted_ingress_addresses: vec!["172.18.128.0/19".parse().unwrap()],
            ..Default::default()
        };
        let resolver = RouteResolver::new(
            &config,
            Arc::new(LiteralLookup(vec![
                "auth-probe".to_string(),
                "u-1".to_string(),
                "whoami".to_string(),
            ])),
        );
        let request = request_from_peer(
            &[
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "netprobe-oidc.apps.golem.cloud"),
            ],
            "172.18.140.7".parse().unwrap(),
            http::Version::HTTP_2,
            "http://worker-service:9006/auth-probe/u-1/whoami?x=1",
            "http",
        );

        let resolved = resolver.resolve_matching_route(&request).await.unwrap();

        assert_eq!(resolved.public_scheme, "https");
        assert_eq!(
            crate::custom_api::oidc::handler::pending_login_original_uri(&resolved, request.uri())
                .unwrap(),
            "https://netprobe-oidc.apps.golem.cloud/auth-probe/u-1/whoami?x=1"
        );
    }
}
