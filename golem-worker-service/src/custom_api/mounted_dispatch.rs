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

use super::call_agent::{CallAgentHandler, route_agent_binding};
use super::error::RequestHandlerError;
use super::raw_handler::RawHandler;
use super::route_resolver::ResolvedRouteEntry;
use super::{ResponseBody, RichRequest, RichRouteBehaviour, RouteExecutionResult};
use crate::api::agents::CreateAgentRequest;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::{AgentId, IdempotencyKey};
use golem_common::schema::ExternalSchemaValue;
use golem_schema::http::{FileMapping, FileResponseHeader};
use golem_schema::schema::render::json_value::from_untrusted_json_value;
use golem_service_base::custom_api::{
    AgentSelection, CreateAgentBehaviour, MountAgent, MountFileSource, MountTarget, PathSegment,
    RouterFileIndexEntry,
};
use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
use http::{HeaderName, HeaderValue, Method, StatusCode};
use std::sync::Arc;

use crate::config::HttpSessionLimits;
use crate::service::worker::{AgentBinding, WorkerService};
use golem_service_base::model::auth::surface::Surface;

/// Owns mounted-route selection and both mounted storage backends. Guest HTTP value/body
/// adaptation remains in [`RawHandler`], while invocation transport/recovery remains in
/// `http_session`.
pub(super) struct MountedDispatch {
    worker_service: Arc<WorkerService>,
    initial_files: Arc<InitialAgentFilesService>,
    file_timeout: std::time::Duration,
}

impl MountedDispatch {
    pub(super) fn new(
        worker_service: Arc<WorkerService>,
        limits: &HttpSessionLimits,
        initial_files: Arc<InitialAgentFilesService>,
    ) -> Self {
        Self {
            worker_service,
            initial_files,
            file_timeout: limits.file_lookup_timeout,
        }
    }

    pub(super) async fn dispatch(
        &self,
        raw_handler: &RawHandler,
        request: &mut RichRequest,
        selected: &ResolvedRouteEntry,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let deadline = tokio::time::Instant::now() + self.file_timeout;
        let mut backend = MountedBackend {
            owner: self,
            raw_handler,
            file_deadline: deadline,
        };
        let dispatch = dispatch_mount(request, selected, &mut backend);
        if matches!(
            &selected.route.behavior,
            RichRouteBehaviour::Mount(mount) if matches!(mount.files, MountFileSource::Live { .. })
        ) {
            tokio::time::timeout_at(deadline, dispatch)
                .await
                .unwrap_or(Err(RequestHandlerError::RawDeadline))
        } else {
            dispatch.await
        }
    }

    pub(super) async fn create(
        &self,
        request: &mut RichRequest,
        selected: &ResolvedRouteEntry,
        behavior: &CreateAgentBehaviour,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        if let Some(name) = request.query_params().keys().min() {
            return Err(RequestHandlerError::UnknownQueryParameter { name: name.clone() });
        }
        let body: serde_json::Value =
            request
                .underlying
                .take_body()
                .into_json()
                .await
                .map_err(|error| RequestHandlerError::BodyIsNotValidJson {
                    error: error.to_string(),
                })?;
        let constructor = &behavior.agent.constructor_input;
        let parameters = from_untrusted_json_value(
            &constructor.graph,
            &constructor.user_supplied_record(),
            &body,
        )
        .map_err(|error| RequestHandlerError::JsonBodyParsingFailed {
            errors: vec![error.to_string()],
        })?;
        let parameters = ExternalSchemaValue::try_from(parameters).map_err(|error| {
            RequestHandlerError::JsonBodyParsingFailed {
                errors: vec![error],
            }
        })?;
        let key = request
            .headers()
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok())
            .map(|value| IdempotencyKey::new(value.to_owned()));
        let agent = self
            .worker_service
            .create_mounted_agent(
                behavior.agent.component_id,
                selected.route.environment_id,
                &behavior.agent.agent_type,
                CreateAgentRequest {
                    parameters,
                    config: Vec::new(),
                    env: Default::default(),
                    keyed: false,
                },
                key,
                super::call_agent::caller_from_request(request)?,
                Surface::HttpRoute,
            )
            .await?;
        let location = create_location(behavior, agent.agent_id)?;
        Ok(RouteExecutionResult {
            status: StatusCode::CREATED,
            headers: http::HeaderMap::from_iter([(
                http::header::LOCATION,
                HeaderValue::from_str(&location).map_err(anyhow::Error::from)?,
            )]),
            body: ResponseBody::PoemBody {
                body: poem::Body::from_json(agent).map_err(anyhow::Error::from)?,
                content_type: Some("application/json"),
            },
        })
    }
}

fn create_location(
    behavior: &CreateAgentBehaviour,
    agent_id: AgentId,
) -> Result<String, RequestHandlerError> {
    let mut capture = 0usize;
    let mut parts = Vec::with_capacity(behavior.location.len());
    for segment in &behavior.location {
        let value = match segment {
            PathSegment::Literal { value } => value.clone(),
            PathSegment::Variable { .. }
                if matches!(&behavior.agent.agent_selection,
                AgentSelection::Path { index } if usize::from(*index) == capture) =>
            {
                capture += 1;
                agent_id.to_string()
            }
            _ => {
                return Err(RequestHandlerError::invariant_violated(
                    "Invalid create Location template",
                ));
            }
        };
        parts.push(urlencoding::encode(&value).into_owned());
    }
    let mut location = format!("/{}", parts.join("/"));
    if let AgentSelection::Query { name } = &behavior.agent.agent_selection {
        location.push('?');
        location.push_str(
            &url::form_urlencoded::Serializer::new(String::new())
                .append_pair(name, &agent_id.to_string())
                .finish(),
        );
    }
    Ok(location)
}

struct MountedBackend<'a> {
    owner: &'a MountedDispatch,
    raw_handler: &'a RawHandler,
    file_deadline: tokio::time::Instant,
}

impl MountBackend for MountedBackend<'_> {
    async fn file(
        &mut self,
        request: &mut RichRequest,
        selected: &ResolvedRouteEntry,
        file: MountFile<'_>,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        match file {
            MountFile::Initial(entry) => super::immutable_files::serve(
                &self.owner.initial_files,
                selected.route.environment_id,
                entry,
                request.underlying.method(),
                request.underlying.headers(),
            )
            .await
            .map(Some),
            MountFile::Live {
                agent,
                constructor,
                binding,
                path,
                directory_request,
            } => {
                super::live_files::serve(
                    &self.owner.worker_service,
                    request,
                    selected,
                    agent,
                    constructor,
                    binding,
                    &path,
                    directory_request,
                    self.file_deadline,
                )
                .await
            }
        }
    }

    async fn handler(
        &mut self,
        request: &mut RichRequest,
        selected: &ResolvedRouteEntry,
        target: &MountTarget,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let MountTarget::AgentMethod(target) = target;
        self.raw_handler.invoke(request, selected, target).await
    }
}

#[allow(dead_code)]
pub(super) enum MountFile<'a> {
    Initial(&'a RouterFileIndexEntry),
    /// A file of an existing agent selected by its key or ID.
    Live {
        agent: &'a MountAgent,
        constructor: Option<&'a ParsedAgentKey>,
        binding: AgentBinding,
        path: String,
        directory_request: bool,
    },
}

pub(super) trait MountBackend {
    /// None means absent; every response or error terminates the selected mount.
    async fn file(
        &mut self,
        request: &mut RichRequest,
        selected: &ResolvedRouteEntry,
        file: MountFile<'_>,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError>;

    async fn handler(
        &mut self,
        request: &mut RichRequest,
        selected: &ResolvedRouteEntry,
        target: &MountTarget,
    ) -> Result<RouteExecutionResult, RequestHandlerError>;
}

#[cfg(test)]
struct PendingMountBackend;

#[cfg(test)]
impl MountBackend for PendingMountBackend {
    async fn file(
        &mut self,
        _: &mut RichRequest,
        _: &ResolvedRouteEntry,
        _: MountFile<'_>,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        Ok(Some(empty_response(StatusCode::NOT_IMPLEMENTED)))
    }

    async fn handler(
        &mut self,
        _: &mut RichRequest,
        _: &ResolvedRouteEntry,
        _: &MountTarget,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        Ok(empty_response(StatusCode::NOT_IMPLEMENTED))
    }
}

/// Called only after the selected route's authentication/session middleware succeeds.
pub(super) async fn dispatch_mount(
    request: &mut RichRequest,
    selected: &ResolvedRouteEntry,
    backend: &mut impl MountBackend,
) -> Result<RouteExecutionResult, RequestHandlerError> {
    let RichRouteBehaviour::Mount(mount) = &selected.route.behavior else {
        return Err(RequestHandlerError::invariant_violated(
            "Expected mounted behavior",
        ));
    };
    let agent = match &mount.files {
        MountFileSource::Router { .. } => None,
        MountFileSource::Live { agent } => {
            let binding = route_agent_binding(request, selected, &agent.agent_selection, |_| {
                AgentBinding::Fresh
            })?;
            let constructor = if matches!(binding, AgentBinding::Id(_)) {
                None
            } else {
                Some(CallAgentHandler::route_constructor(
                    selected,
                    &agent.agent_type,
                    &agent.constructor_input,
                    &agent.constructor_parameters,
                )?)
            };
            Some((constructor, binding))
        }
    };
    let relative = &selected.request_target.segments()[selected.route.path.len()..];
    let directory_request = !relative.is_empty() && selected.request_target.trailing_slash();
    if matches!(*request.underlying.method(), Method::GET | Method::HEAD) {
        for mapping in &mount.file_bindings {
            let Some(path) = mapping_target(mapping, relative, directory_request) else {
                continue;
            };
            let file = match &mount.files {
                MountFileSource::Router { file_index, .. } => {
                    if let Some(entry) = file_index.iter().find(|entry| entry.path == path) {
                        if directory_request {
                            return Ok(empty_response(StatusCode::FORBIDDEN));
                        }
                        MountFile::Initial(entry)
                    } else if file_index.iter().any(|entry| {
                        entry
                            .path
                            .strip_prefix(path.trim_end_matches('/'))
                            .is_some_and(|rest| rest.starts_with('/'))
                    }) {
                        return Ok(empty_response(StatusCode::FORBIDDEN));
                    } else {
                        continue;
                    }
                }
                MountFileSource::Live { agent: target } => {
                    let (constructor, binding) = agent.as_ref().unwrap();
                    MountFile::Live {
                        agent: target,
                        constructor: constructor.as_ref(),
                        binding: binding.clone(),
                        path,
                        directory_request,
                    }
                }
            };
            if let Some(mut response) = backend.file(request, selected, file).await? {
                if matches!(
                    response.status,
                    StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
                ) {
                    apply_file_response_headers(&mut response, &mount.file_response_headers);
                }
                return Ok(response);
            }
            if matches!(mount.files, MountFileSource::Router { .. }) {
                // The immutable index promised a blob. Missing storage is not a mapping miss.
                return Ok(empty_response(StatusCode::INTERNAL_SERVER_ERROR));
            }
        }
    }
    if let Some(target) = &mount.handler {
        backend.handler(request, selected, target).await
    } else {
        Ok(empty_response(StatusCode::NOT_FOUND))
    }
}

fn apply_file_response_headers(
    response: &mut RouteExecutionResult,
    configured: &[FileResponseHeader],
) {
    for header in configured {
        let name = HeaderName::from_bytes(header.name.as_bytes())
            .expect("file response header names were validated during deployment");
        let value = HeaderValue::from_bytes(header.value.as_bytes())
            .expect("file response header values were validated during deployment");
        response.headers.insert(name, value);
    }
}

fn mapping_target(
    mapping: &FileMapping,
    relative: &[String],
    directory_request: bool,
) -> Option<String> {
    match mapping {
        FileMapping::Exact(exact) if !directory_request && exact.public_path == relative => {
            Some(exact.file_path.clone())
        }
        FileMapping::Subtree(subtree) if relative.starts_with(&subtree.public_prefix) => {
            let suffix = &relative[subtree.public_prefix.len()..];
            let path = if suffix.is_empty() {
                subtree.filesystem_root.clone()
            } else {
                format!(
                    "{}/{}",
                    subtree.filesystem_root.trim_end_matches('/'),
                    suffix.join("/")
                )
            };
            Some(path)
        }
        _ => None,
    }
}

fn empty_response(status: StatusCode) -> RouteExecutionResult {
    RouteExecutionResult {
        status,
        headers: http::HeaderMap::new(),
        body: ResponseBody::NoBody,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_common::model::agent::AgentFileContentHash;
    use golem_common::schema::{InputSchema, OutputSchema, SchemaGraph, SchemaType};
    use golem_service_base::custom_api::{
        CompiledInputSchema, CompiledOutputSchema, MountAgent, MountAgentMethod, RouteBehaviour,
        RouterMethod,
    };
    use std::collections::HashMap;
    use test_r::test;

    #[derive(Default)]
    struct Backend {
        states: HashMap<String, String>,
        attempts: Vec<(String, bool)>,
        agents: Vec<String>,
        handler_calls: usize,
    }

    impl MountBackend for Backend {
        async fn file(
            &mut self,
            _: &mut RichRequest,
            _: &ResolvedRouteEntry,
            file: MountFile<'_>,
        ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
            let (path, directory) = match file {
                MountFile::Initial(entry) => (entry.path.clone(), false),
                MountFile::Live {
                    constructor,
                    binding,
                    path,
                    directory_request,
                    ..
                } => {
                    self.agents.push(match binding {
                        AgentBinding::Id(id) => {
                            assert!(constructor.is_none());
                            id.to_string()
                        }
                        _ => constructor.unwrap().to_string(),
                    });
                    (path, directory_request)
                }
            };
            self.attempts.push((path.clone(), directory));
            match self
                .states
                .get(&path)
                .map(String::as_str)
                .unwrap_or("absent")
            {
                "absent" | "missing-blob" => Ok(None),
                "missing-agent" => Ok(Some(empty_response(StatusCode::NOT_FOUND))),
                "permission" | "directory" | "symlink" => {
                    Ok(Some(empty_response(StatusCode::FORBIDDEN)))
                }
                "initialization" => Err(anyhow::anyhow!("initialization failed").into()),
                "found" => Ok(Some(empty_response(StatusCode::OK))),
                "partial" => Ok(Some(empty_response(StatusCode::PARTIAL_CONTENT))),
                "not-modified" => Ok(Some(empty_response(StatusCode::NOT_MODIFIED))),
                "precondition" => Ok(Some(empty_response(StatusCode::PRECONDITION_FAILED))),
                "range" => Ok(Some(empty_response(StatusCode::RANGE_NOT_SATISFIABLE))),
                other => panic!("Unexpected file state {other}"),
            }
        }

        async fn handler(
            &mut self,
            _: &mut RichRequest,
            _: &ResolvedRouteEntry,
            _: &MountTarget,
        ) -> Result<RouteExecutionResult, RequestHandlerError> {
            self.handler_calls += 1;
            Ok(empty_response(StatusCode::ACCEPTED))
        }
    }

    fn index_entry(path: &str) -> RouterFileIndexEntry {
        RouterFileIndexEntry {
            path: path.into(),
            blob_key: AgentFileContentHash(golem_common::model::diff::Hash::empty()),
            size: 3,
        }
    }

    fn handler(name: &str, agent: &MountAgent) -> MountTarget {
        MountTarget::AgentMethod(MountAgentMethod {
            agent: agent.clone(),
            method: RouterMethod {
                method_name: name.into(),
                input: CompiledInputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    input_schema: InputSchema::Parameters(vec![]),
                },
                output: CompiledOutputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    output_schema: OutputSchema::Unit,
                },
            },
        })
    }

    #[test]
    async fn id_files_do_not_require_constructor_values_and_target_misses_are_terminal() {
        let id = AgentId(uuid::Uuid::new_v4());
        for query in [false, true] {
            for method in [Method::GET, Method::HEAD] {
                let mut route = test_route(
                    1,
                    if query { "/users" } else { "/users/{id}" },
                    None,
                    "filesystem",
                );
                let RouteBehaviour::Mount(mount) = &mut route.behavior else {
                    unreachable!()
                };
                let MountFileSource::Live { agent } = &mut mount.files else {
                    unreachable!()
                };
                agent.agent_selection = if query {
                    AgentSelection::Query {
                        name: "instance".into(),
                    }
                } else {
                    AgentSelection::Path { index: 0.into() }
                };
                agent.constructor_input = CompiledInputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![
                        golem_common::schema::NamedFieldType {
                            name: "required".into(),
                            body: SchemaType::string(),
                            metadata: Default::default(),
                        },
                    ])),
                    input_schema: InputSchema::parameters([
                        golem_common::schema::NamedField::user_supplied(
                            "required",
                            SchemaType::string(),
                        ),
                    ]),
                };
                mount.file_bindings =
                    FileMapping::compile_list([("/*", "/public/$1"), ("/*", "/fallback/$1")])
                        .unwrap();
                let resolver = test_resolver(vec![route]);
                let target = if query {
                    format!("/users/file?instance={id}")
                } else {
                    format!("/users/{id}/file")
                };
                let request = poem::Request::builder()
                    .uri(target.parse().unwrap())
                    .method(method)
                    .header("host", "example.com")
                    .finish();
                let selected = resolver.resolve_matching_route(&request).await.unwrap();
                let mut backend = Backend {
                    states: HashMap::from([
                        ("/public/file".into(), "missing-agent".into()),
                        ("/fallback/file".into(), "found".into()),
                    ]),
                    ..Default::default()
                };
                let response =
                    dispatch_mount(&mut RichRequest::new(request), &selected, &mut backend)
                        .await
                        .unwrap();
                assert_eq!(response.status, StatusCode::NOT_FOUND);
                assert_eq!(backend.attempts.len(), 1);
                assert_eq!(backend.agents, [id.to_string()]);
                assert_eq!(backend.handler_calls, 0);
            }
        }
    }

    #[test]
    async fn shared_mapping_dispatch_corpus() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
        ))
        .unwrap();
        for id in [
            "route-root-empty-suffix",
            "route-mount-root-trailing-slash",
            "route-child-exhaustion-no-parent",
            "route-earlier-subtree-beats-exact",
            "route-absence-advances",
            "route-permission-does-not-advance",
            "route-storage-does-not-advance",
            "route-static-exhaustion-handler",
            "route-exact-file-trailing-slash-miss",
            "route-concrete-method-only",
            "route-plain-options-any",
        ] {
            let case = corpus["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["id"] == id)
                .unwrap();
            let input = &case["input"];
            let mut backend = Backend::default();
            if let Some(files) = input["files"].as_object() {
                for (path, state) in files {
                    backend
                        .states
                        .insert(path.clone(), state.as_str().unwrap().into());
                }
            }
            let mut routes: Vec<_> = input["mounts"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, mount)| {
                    let mut route =
                        test_route(i as i32, mount["path"].as_str().unwrap(), None, "router");
                    let RouteBehaviour::Mount(router) = &mut route.behavior else {
                        unreachable!()
                    };
                    router.file_bindings = mount["mappings"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|m| {
                            FileMapping::compile(m[0].as_str().unwrap(), m[1].as_str().unwrap())
                                .unwrap()
                        })
                        .collect();
                    router.handler = mount["handler"]
                        .as_str()
                        .map(|name| handler(name, router.files.agent()));
                    let MountFileSource::Router { file_index, .. } = &mut router.files else {
                        unreachable!()
                    };
                    *file_index = backend
                        .states
                        .iter()
                        .filter(|(_, state)| *state != "absent")
                        .map(|(path, _)| index_entry(path))
                        .collect();
                    route
                })
                .collect();
            for (i, typed) in input["typed"].as_array().unwrap().iter().enumerate() {
                routes.push(test_route(
                    100 + i as i32,
                    typed["path"].as_str().unwrap(),
                    typed["method"].as_str(),
                    "typed",
                ));
            }
            let resolver = test_resolver(routes);
            let request = poem::Request::builder()
                .uri(input["target"].as_str().unwrap().parse().unwrap())
                .method(input["method"].as_str().unwrap().parse().unwrap())
                .header("host", "example.com")
                .finish();
            let selected = resolver.resolve_matching_route(&request).await.unwrap();
            let result = dispatch_mount(&mut RichRequest::new(request), &selected, &mut backend)
                .await
                .unwrap();
            let expected = &case["expect"];
            let calls = expected["handler_calls"].as_u64().unwrap_or(0);
            let status = expected["status"]
                .as_u64()
                .unwrap_or(if calls == 1 { 202 } else { 200 });
            assert_eq!(u64::from(result.status.as_u16()), status, "{id}");
            assert_eq!(backend.handler_calls as u64, calls, "{id}");
            // Index absence is resolved without a backend call, including HEAD.
            let attempts = expected["attempted_files"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| p.as_str().unwrap())
                .filter(|path| input["files"][*path] != "absent")
                .collect::<Vec<_>>();
            assert_eq!(
                backend
                    .attempts
                    .iter()
                    .map(|(path, _)| path.as_str())
                    .collect::<Vec<_>>(),
                attempts,
                "{id}"
            );
        }
    }

    #[test]
    async fn live_constructor_and_terminal_outcomes_preserve_checked_suffix() {
        use golem_service_base::custom_api::{ConstructorParameter, PathSegmentType};
        for (state, expected) in [
            ("found", 200),
            ("absent", 404),
            ("permission", 403),
            ("directory", 403),
            ("symlink", 403),
            ("initialization", 500),
        ] {
            let mut route = test_route(1, "/users/{id}", None, "filesystem");
            let RouteBehaviour::Mount(mount) = &mut route.behavior else {
                unreachable!()
            };
            let MountFileSource::Live { agent: filesystem } = &mut mount.files else {
                unreachable!()
            };
            let input =
                InputSchema::Parameters(vec![golem_common::schema::NamedField::user_supplied(
                    "id",
                    SchemaType::u64(),
                )]);
            filesystem.constructor_input = CompiledInputSchema {
                graph: SchemaGraph::anonymous(SchemaType::record(vec![
                    golem_common::schema::NamedFieldType {
                        name: "id".into(),
                        body: SchemaType::u64(),
                        metadata: Default::default(),
                    },
                ])),
                input_schema: input,
            };
            filesystem.constructor_parameters = vec![ConstructorParameter::Path {
                path_segment_index: golem_service_base::model::SafeIndex::new(0),
                parameter_type: PathSegmentType::U64,
            }];
            mount.file_bindings =
                FileMapping::compile_list([("/*", "/public/$1"), ("/*", "/other/$1")]).unwrap();
            let resolver = test_resolver(vec![route]);
            for (id, directory) in [("42", true), ("invalid", false)] {
                let request = poem::Request::builder()
                    .uri(
                        format!("/users/{id}/%252e%252e{}", if directory { "/" } else { "" })
                            .parse()
                            .unwrap(),
                    )
                    .header("host", "example.com")
                    .finish();
                let selected = resolver.resolve_matching_route(&request).await.unwrap();
                let mut backend = Backend {
                    states: HashMap::from([("/public/%2e%2e".into(), state.into())]),
                    ..Default::default()
                };
                let result =
                    dispatch_mount(&mut RichRequest::new(request), &selected, &mut backend).await;
                if id == "invalid" {
                    assert!(matches!(
                        result,
                        Err(RequestHandlerError::ValueParsingFailed { .. })
                    ));
                    assert!(backend.attempts.is_empty());
                } else {
                    if expected == 500 {
                        assert!(result.is_err());
                    } else {
                        assert_eq!(result.unwrap().status.as_u16(), expected);
                    }
                    assert_eq!(backend.attempts[0], ("/public/%2e%2e".into(), true));
                    assert_eq!(
                        backend.attempts.len(),
                        if state == "absent" { 2 } else { 1 }
                    );
                    assert_eq!(backend.agents[0], "agent1(42)");
                }
                assert_eq!(backend.handler_calls, 0);
            }
        }
    }

    #[test]
    async fn configured_headers_apply_only_to_file_representation_responses() {
        for (state, expected_status, has_headers) in [
            ("found", StatusCode::OK, true),
            ("partial", StatusCode::PARTIAL_CONTENT, true),
            ("not-modified", StatusCode::NOT_MODIFIED, true),
            ("permission", StatusCode::FORBIDDEN, false),
            ("precondition", StatusCode::PRECONDITION_FAILED, false),
            ("range", StatusCode::RANGE_NOT_SATISFIABLE, false),
        ] {
            let mut route = test_route(1, "/site", None, "router");
            let RouteBehaviour::Mount(router) = &mut route.behavior else {
                unreachable!()
            };
            router.file_bindings = FileMapping::compile_list([("/app.js", "/app.js")]).unwrap();
            let MountFileSource::Router { file_index, .. } = &mut router.files else {
                unreachable!()
            };
            *file_index = vec![index_entry("/app.js")];
            router.file_response_headers = vec![
                FileResponseHeader {
                    name: "content-security-policy".into(),
                    value: "default-src 'none'".into(),
                },
                FileResponseHeader {
                    name: "referrer-policy".into(),
                    value: "no-referrer".into(),
                },
            ];
            let resolver = test_resolver(vec![route]);
            let request = poem::Request::builder()
                .uri("/site/app.js".parse().unwrap())
                .header("host", "example.com")
                .finish();
            let selected = resolver.resolve_matching_route(&request).await.unwrap();
            let mut backend = Backend {
                states: HashMap::from([("/app.js".into(), state.into())]),
                ..Default::default()
            };
            let response = dispatch_mount(&mut RichRequest::new(request), &selected, &mut backend)
                .await
                .unwrap();
            assert_eq!(response.status, expected_status);
            assert_eq!(
                response.headers.get("content-security-policy").is_some(),
                has_headers
            );
            assert_eq!(
                response.headers.get("referrer-policy").is_some(),
                has_headers
            );
        }

        let mut route = test_route(1, "/site", None, "router");
        let RouteBehaviour::Mount(router) = &mut route.behavior else {
            unreachable!()
        };
        router.file_bindings = FileMapping::compile_list([("/app.js", "/app.js")]).unwrap();
        router.handler = Some(handler("serve", router.files.agent()));
        router.file_response_headers = vec![FileResponseHeader {
            name: "referrer-policy".into(),
            value: "no-referrer".into(),
        }];
        let resolver = test_resolver(vec![route]);
        let request = poem::Request::builder()
            .uri("/site/missing.js".parse().unwrap())
            .header("host", "example.com")
            .finish();
        let selected = resolver.resolve_matching_route(&request).await.unwrap();
        let response = dispatch_mount(
            &mut RichRequest::new(request),
            &selected,
            &mut Backend::default(),
        )
        .await
        .unwrap();
        assert_eq!(response.status, StatusCode::ACCEPTED);
        assert!(!response.headers.contains_key("referrer-policy"));
    }

    #[test]
    async fn immutable_directories_and_pending_actions_are_terminal() {
        let mut route = test_route(1, "/m", None, "router");
        let RouteBehaviour::Mount(router) = &mut route.behavior else {
            unreachable!()
        };
        router.file_bindings = FileMapping::compile_list([("/*", "/public/$1")]).unwrap();
        router.handler = Some(handler("fallback", router.files.agent()));
        let MountFileSource::Router { file_index, .. } = &mut router.files else {
            unreachable!()
        };
        *file_index = vec![index_entry("/public/a/file")];
        let resolver = test_resolver(vec![route]);
        for (path, status) in [
            ("/m/a", 403),
            ("/m/a/", 403),
            ("/m/a/file/", 403),
            ("/m/a/file", 501),
            ("/m/missing", 501),
        ] {
            let request = poem::Request::builder()
                .uri(path.parse().unwrap())
                .header("host", "example.com")
                .finish();
            let selected = resolver.resolve_matching_route(&request).await.unwrap();
            assert_eq!(
                dispatch_mount(
                    &mut RichRequest::new(request),
                    &selected,
                    &mut PendingMountBackend
                )
                .await
                .unwrap()
                .status
                .as_u16(),
                status,
                "{path}"
            );
        }
    }
}
