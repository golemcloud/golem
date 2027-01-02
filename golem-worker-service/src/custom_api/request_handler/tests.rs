use super::*;
use crate::config::RouteResolverConfig;
use crate::custom_api::api_definition_lookup::{
    ApiDefinitionLookupError, HttpApiDefinitionsLookup,
};
use crate::custom_api::oidc::DefaultIdentityProvider;
use crate::custom_api::oidc::model::{
    AuthorizationCode, BearerToken, McpPendingAuth, McpProxyCodeEntry, PendingOidcLogin,
    PendingPkceLogin, PkceAuthorizationCode, PkceBearerCredential, PkceBinding, SessionId,
};
use crate::custom_api::oidc::session_store::{SessionStore, SessionStoreError};
use crate::mcp::InvocationHarness;
use async_trait::async_trait;
use golem_common::model::AgentInvocationOutput;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{AgentMode, AgentTypeName, HttpMethod};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::schema::{
    AgentConstructorSchema, InputSchema, OutputSchema, SchemaGraph, SchemaType,
};
use golem_schema::Empty;
use golem_service_base::custom_api::{
    AgentRouteMode, CallAgentBehaviour, CompiledInputSchema, CompiledOutputSchema, CompiledRoute,
    CompiledRoutes, CompiledSchema, CorsOptions, DurableStreamRepresentation,
    DurableStreamRoutePolicy, DurableStreamSlot, DurableStreamSlotDirection, MountAgentMethod,
    MountTarget, OriginPattern, PathSegment, RequestBodySchema, RouteBehaviour, RouteSecurity,
    SessionFromHeaderRouteSecurity,
};
use std::collections::HashMap;
use std::time::Duration;
use test_r::test;

#[path = "live_files_tests.rs"]
mod live_files;

fn compiled_input(input_schema: InputSchema) -> CompiledInputSchema {
    let graph = SchemaGraph::anonymous(SchemaType::record(
        input_schema
            .fields()
            .iter()
            .map(|field| golem_common::schema::NamedFieldType {
                name: field.name.clone(),
                body: field.schema.clone(),
                metadata: field.metadata.clone(),
            })
            .collect(),
    ));
    CompiledInputSchema {
        graph,
        input_schema,
    }
}

#[test]
async fn authenticated_finalization_preserves_repeated_no_store() {
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};

    for kind in ["typed", "router", "filesystem"] {
        for no_store_first in [false, true] {
            let mut route = test_route(
                1,
                "/",
                if kind == "typed" { Some("GET") } else { None },
                kind,
            );
            route.security = RouteSecurity::SessionFromHeader(SessionFromHeaderRouteSecurity {
                header_name: "x-session".into(),
            });
            let resolver = test_resolver(vec![route]);
            let request = Request::builder()
                .uri("/".parse().unwrap())
                .header("host", "example.com")
                .header("x-session", "{}")
                .finish();
            let selected = resolver.resolve_matching_route(&request).await.unwrap();
            let mut request = RichRequest::new(request);
            apply_session_from_header_security_middleware(&mut request, &selected).unwrap();
            assert!(request.authenticated_session().is_some());
            let mut response = Response::default();
            let values = if no_store_first {
                ["No-StOrE", "public, max-age=600"]
            } else {
                ["public, max-age=600", "No-StOrE"]
            };
            for value in values {
                response
                    .headers_mut()
                    .append(http::header::CACHE_CONTROL, value.parse().unwrap());
            }
            response.headers_mut().insert(
                http::header::EXPIRES,
                "Thu, 01 Dec 2094 16:00:00 GMT".parse().unwrap(),
            );
            let response = finish_selected_response(Ok(response), &request, &selected).unwrap();
            let directives = response
                .headers()
                .get_all(http::header::CACHE_CONTROL)
                .iter()
                .flat_map(|value| value.to_str().unwrap().split(','))
                .map(str::trim)
                .collect::<Vec<_>>();
            assert!(
                directives
                    .iter()
                    .any(|value| value.eq_ignore_ascii_case("private"))
            );
            assert!(
                directives
                    .iter()
                    .any(|value| value.eq_ignore_ascii_case("no-store"))
            );
            assert!(!directives.iter().any(|value| value.starts_with("max-age=")));
            assert!(!response.headers().contains_key(http::header::EXPIRES));
        }
    }
}

#[test]
async fn typed_cache_privacy_follows_authentication_not_principal_usage() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_common::model::agent::{CachePolicy, CachePolicyTtl, ReadOnlyConfig};
    use golem_common::model::{AgentFingerprint, OplogIndex};

    for authenticated in [false, true] {
        for no_store in [false, true] {
            let harness = InvocationHarness::new(
                AgentInvocationOutput {
                    result: golem_common::model::AgentInvocationResult::AgentMethod {
                        output: golem_common::schema::SchemaValue::Tuple { elements: vec![] },
                    },
                    consumed_fuel: None,
                    invocation_status: None,
                    component_revision: None,
                    agent_id: None,
                    idempotency_key: None,
                    oplog_index: Some(OplogIndex::from_u64(17)),
                    agent_fingerprint: Some(AgentFingerprint(uuid::Uuid::new_v4())),
                    background_failure: None,
                },
                AgentConstructorSchema {
                    name: None,
                    description: String::new(),
                    prompt_hint: None,
                    input_schema: InputSchema::Parameters(vec![]),
                },
                vec![golem_common::schema::AgentMethodSchema {
                    name: "run".into(),
                    description: String::new(),
                    prompt_hint: None,
                    input_schema: InputSchema::Parameters(vec![]),
                    output_schema: OutputSchema::Unit,
                    http_endpoint: vec![],
                    read_only: None,
                }],
            );
            let mut route = test_route(1, "/cache", Some("GET"), "typed");
            if authenticated {
                route.security = RouteSecurity::SessionFromHeader(SessionFromHeaderRouteSecurity {
                    header_name: "x-session".into(),
                });
            }
            let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
                unreachable!()
            };
            call.component_id = harness.component_id;
            call.agent_type = AgentTypeName("mcp-agent".into());
            call.read_only = Some(ReadOnlyConfig {
                cache_policy: if no_store {
                    CachePolicy::NoCache(Empty {})
                } else {
                    CachePolicy::Ttl(CachePolicyTtl {
                        duration_nanos: 90_500_000_000,
                    })
                },
            });
            let mut post = test_route(2, "/cache", Some("POST"), "typed");
            post.behavior = RouteBehaviour::CallAgent(call.clone());
            let mut head = test_route(3, "/cache", Some("HEAD"), "typed");
            head.behavior = RouteBehaviour::CallAgent(call.clone());
            post.security = route.security.clone();
            head.security = route.security.clone();
            let endpoint = CustomApiPoemEndpoint::new(Arc::new(request_handler_with_worker(
                test_resolver(vec![route, post, head]),
                Arc::new(InitialAgentFilesService::new(Arc::new(
                    golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
                ))),
                harness.worker_service.clone(),
            )));
            for method in [http::Method::GET, http::Method::HEAD, http::Method::POST] {
                let response = endpoint
                    .execute(
                        Request::builder()
                            .method(method.clone())
                            .uri("/cache".parse().unwrap())
                            .header("host", "example.com")
                            .header("x-session", "{}")
                            .finish(),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                let eligible = method != http::Method::POST;
                let expected = match (authenticated, no_store, eligible) {
                    (true, true, true) => Some("private, no-store"),
                    (true, _, _) => Some("private, no-cache"),
                    (false, true, true) => Some("no-store"),
                    (false, false, true) => Some("public, max-age=90"),
                    (false, _, false) => None,
                };
                assert_eq!(
                    response
                        .headers()
                        .get(http::header::CACHE_CONTROL)
                        .map(|v| v.to_str().unwrap()),
                    expected
                );
                assert_eq!(
                    response.headers().contains_key(http::header::ETAG),
                    eligible && !no_store
                );
                if !authenticated {
                    assert_eq!(
                        response.headers()[http::header::VARY],
                        "Authorization, Cookie, Golem-Token"
                    );
                }
                assert!(response.into_body().into_vec().await.unwrap().is_empty());
            }
        }
    }
}

#[test]
async fn http_method_arguments_use_the_deployed_schema() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_common::schema::{AgentMethodSchema, NamedField, SchemaValue};
    use golem_service_base::custom_api::{MethodParameter, PathSegmentType, QueryOrHeaderType};

    let input = InputSchema::parameters([
        NamedField::user_supplied("count", SchemaType::u32()),
        NamedField::user_supplied("message", SchemaType::string()),
        NamedField::user_supplied("suffix", SchemaType::string()),
    ]);
    let harness = route_harness(
        "oracle-agent",
        DURABLE_STREAM_COMPONENT,
        vec![AgentMethodSchema {
            name: "run".into(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([NamedField::user_supplied(
                "count",
                SchemaType::string(),
            )]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        }],
    );
    let mut route = test_route(1, "/run", Some("POST"), "typed");
    let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
        unreachable!()
    };
    call.component_id = harness.component_id;
    call.agent_type = harness.agent_type.type_name.clone();
    call.method_input = compiled_input(input);
    call.body = RequestBodySchema::JsonBody {
        expected: CompiledSchema {
            graph: SchemaGraph::anonymous(SchemaType::record_from_fields([
                ("text", SchemaType::string()),
                ("tail", SchemaType::string()),
            ])),
        },
    };
    call.method_parameters = vec![
        MethodParameter::Query {
            query_parameter_name: "wire".into(),
            parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::U32),
        },
        MethodParameter::JsonObjectBodyField {
            field_index: 0.into(),
        },
        MethodParameter::JsonObjectBodyField {
            field_index: 1.into(),
        },
    ];
    let durable_call = call.clone();
    let handler = request_handler_with_worker(
        test_resolver(vec![route]),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
    );
    let endpoint = CustomApiPoemEndpoint::new(Arc::new(handler));
    let response = endpoint
        .execute(
            Request::builder()
                .method(http::Method::POST)
                .uri("/run?wire=7".parse().unwrap())
                .header("host", "example.com")
                .header("content-type", "application/json")
                .body(r#"{"tail":"!","text":"hello"}"#),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "{}",
        response.into_body().into_string().await.unwrap()
    );
    assert_eq!(
        harness.recorded_method_params(),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::U32(7),
                SchemaValue::String("hello".into()),
                SchemaValue::String("!".into())
            ],
        }
    );

    let mut route = test_route(1, "/run", Some("PUT"), "typed");
    route.behavior = RouteBehaviour::CallAgent(durable_call);
    let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
        unreachable!()
    };
    call.route_mode = AgentRouteMode::DurableStreams;
    call.method_input = compiled_input(InputSchema::parameters([
        NamedField::user_supplied("numbers", SchemaType::stream(Some(SchemaType::u32()))),
        NamedField::user_supplied("count", SchemaType::u32()),
        NamedField::user_supplied("message", SchemaType::string()),
        NamedField::user_supplied("labels", SchemaType::stream(Some(SchemaType::string()))),
        NamedField::user_supplied("suffix", SchemaType::string()),
    ]));
    call.durable_streams = Some(DurableStreamRoutePolicy {
        family_id: 1,
        slots: ["numbers", "labels"]
            .into_iter()
            .map(|name| DurableStreamSlot {
                canonical_name: name.into(),
                public_name: name.into(),
                direction: DurableStreamSlotDirection::Input,
                content_type: "application/json".into(),
                representation: DurableStreamRepresentation::Json,
            })
            .collect(),
        allow_external_writes: true,
        allow_stream_delete: false,
        allow_invocation_delete: false,
        load: None,
    });
    let handler = request_handler_with_worker(
        test_resolver(vec![route]),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
    );
    let response = CustomApiPoemEndpoint::new(Arc::new(handler))
        .execute(
            Request::builder()
                .method(http::Method::PUT)
                .uri("/run?wire=7".parse().unwrap())
                .header("host", "example.com")
                .header("content-type", "application/json")
                .body(r#"{"tail":"!","text":"hello"}"#),
        )
        .await;
    // The harness records dispatch, then deliberately refuses session creation.
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let inputs = harness.recorded_method_inputs();
    assert_eq!(inputs.len(), 2);
    let Some(golem_common::model::agent::AgentMethodInput::Native(input)) = &inputs[1] else {
        panic!("expected deployed native input")
    };
    let value = input
        .decode(|ordinal, handle| {
            assert!(handle.is_none());
            Ok(golem_common::schema::stream::SchemaValueStream::from_host_endpoint(ordinal as u64))
        })
        .unwrap();
    let SchemaValue::Record { fields } = value else {
        panic!("expected deployed argument order")
    };
    assert_eq!(fields[1], SchemaValue::U32(7));
    assert_eq!(fields[2], SchemaValue::String("hello".into()));
    assert_eq!(fields[4], SchemaValue::String("!".into()));
    for (index, ordinal) in [(0, 0u64), (3, 1u64)] {
        let SchemaValue::Stream(stream) = &fields[index] else {
            panic!("expected interleaved stream")
        };
        assert_eq!(
            stream.with_host_endpoint::<u64, _>(|id| *id).unwrap(),
            ordinal
        );
    }
}

#[test]
async fn bound_input_errors_preserve_codes_names_and_protocol_bodies() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_common::schema::NamedField;
    use golem_common::schema::schema_type::{NumericBound, NumericRestrictions};
    use golem_service_base::custom_api::{MethodParameter, PathSegmentType, QueryOrHeaderType};
    use golem_service_base::model::SafeIndex;

    let mut failures = Vec::new();
    for durable in [false, true] {
        for binding in ["query", "header", "path", "map", "optional-map"] {
            if durable && binding == "path" {
                continue;
            }
            let harness = invocation_harness();
            let mut route = test_route(
                1,
                if binding == "path" { "/{wire}" } else { "/run" },
                Some(if durable { "PUT" } else { "GET" }),
                "typed",
            );
            let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
                unreachable!()
            };
            call.component_id = harness.component_id;
            call.agent_type = harness.agent_type.type_name.clone();
            let map = binding.ends_with("map");
            let input_type = if map {
                let ty = SchemaType::map(SchemaType::string(), SchemaType::bool());
                if binding == "optional-map" {
                    SchemaType::option(ty)
                } else {
                    ty
                }
            } else {
                SchemaType::U32 {
                    restrictions: Some(NumericRestrictions {
                        min: Some(NumericBound::Unsigned(2)),
                        max: None,
                        unit: None,
                    }),
                    metadata: Default::default(),
                }
            };
            call.method_input = CompiledInputSchema {
                graph: SchemaGraph::empty(),
                input_schema: InputSchema::parameters([NamedField::user_supplied(
                    "amount", input_type,
                )]),
            };
            call.method_input.graph = SchemaGraph::anonymous(SchemaType::record(
                call.method_input
                    .input_schema
                    .fields()
                    .iter()
                    .map(|field| golem_common::schema::NamedFieldType {
                        name: field.name.clone(),
                        body: field.schema.clone(),
                        metadata: field.metadata.clone(),
                    })
                    .collect(),
            ));
            call.method_parameters = vec![match binding {
                "map" | "optional-map" => {
                    let ty = QueryOrHeaderType::Map {
                        key: PathSegmentType::Str,
                        value: PathSegmentType::Bool,
                    };
                    MethodParameter::Query {
                        query_parameter_name: "wire".into(),
                        parameter_type: if binding == "optional-map" {
                            QueryOrHeaderType::Option {
                                owner: None,
                                name: None,
                                inner: Box::new(ty),
                            }
                        } else {
                            ty
                        },
                    }
                }
                "query" => MethodParameter::Query {
                    query_parameter_name: "wire".into(),
                    parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::U32),
                },
                "header" => MethodParameter::Header {
                    header_name: "x-wire".into(),
                    parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::U32),
                },
                _ => MethodParameter::Path {
                    path_segment_index: SafeIndex::new(0),
                    parameter_type: PathSegmentType::U32,
                },
            }];
            if durable {
                call.route_mode = AgentRouteMode::DurableStreams;
                call.durable_streams = Some(DurableStreamRoutePolicy {
                    family_id: 1,
                    slots: vec![DurableStreamSlot {
                        canonical_name: "events".into(),
                        public_name: "events".into(),
                        direction: DurableStreamSlotDirection::Output,
                        content_type: "application/json".into(),
                        representation: DurableStreamRepresentation::Json,
                    }],
                    allow_external_writes: false,
                    allow_stream_delete: false,
                    allow_invocation_delete: false,
                    load: None,
                });
            }
            let handler = request_handler_with_worker(
                test_resolver(vec![route]),
                Arc::new(InitialAgentFilesService::new(Arc::new(
                    golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
                ))),
                harness.worker_service.clone(),
            );
            let endpoint = CustomApiPoemEndpoint::new(Arc::new(handler));
            let cases: &[(&str, &[&str], &str, &str)] = match binding {
                "map" | "optional-map" => &[
                    ("/run?wire=x", &[], "REQUEST_VALUE_PARSING_FAILED", "amount"),
                    (
                        "/run?w%69re=x&wire[env]=true",
                        &[],
                        "REQUEST_VALUE_PARSING_FAILED",
                        "amount",
                    ),
                ],
                "query" => &[
                    ("/run", &[], "REQUEST_MISSING_VALUE", "amount"),
                    (
                        "/run?wire=3&wire=4",
                        &[],
                        "REQUEST_TOO_MANY_VALUES",
                        "amount",
                    ),
                    (
                        "/run?wire=bad",
                        &[],
                        "REQUEST_VALUE_PARSING_FAILED",
                        "amount",
                    ),
                    ("/run?wire=1", &[], "REQUEST_VALUE_PARSING_FAILED", "amount"),
                    (
                        "/run?surprise=3",
                        &[],
                        "REQUEST_VALUE_PARSING_FAILED",
                        "surprise",
                    ),
                ],
                "header" => &[
                    ("/run", &[], "REQUEST_MISSING_VALUE", "amount"),
                    ("/run", &["3", "4"], "REQUEST_TOO_MANY_VALUES", "amount"),
                    ("/run", &["bad"], "REQUEST_VALUE_PARSING_FAILED", "amount"),
                    ("/run", &["1"], "REQUEST_VALUE_PARSING_FAILED", "amount"),
                ],
                _ => &[
                    ("/bad", &[], "REQUEST_VALUE_PARSING_FAILED", "amount"),
                    ("/1", &[], "REQUEST_VALUE_PARSING_FAILED", "amount"),
                ],
            };
            for (target, headers, code, detail) in cases {
                let mut request = Request::builder()
                    .method(if durable {
                        http::Method::PUT
                    } else {
                        http::Method::GET
                    })
                    .uri(target.parse().unwrap())
                    .header("host", "example.com");
                for value in *headers {
                    request = request.header("x-wire", *value);
                }
                let response = endpoint.execute(request.finish()).await;
                if response.status() != StatusCode::BAD_REQUEST {
                    let status = response.status();
                    panic!(
                        "{durable} {binding} {target}: expected 400, got {status}: {}",
                        response.into_body().into_string().await.unwrap()
                    );
                }
                if durable {
                    let has_content_type =
                        response.headers().contains_key(http::header::CONTENT_TYPE);
                    let body = response.into_body().into_bytes().await.unwrap();
                    if has_content_type || !body.is_empty() {
                        failures.push(format!(
                            "DurableStreams {binding} {target}: expected empty 400, got {body:?}"
                        ));
                    }
                } else {
                    let body: serde_json::Value = response.into_body().into_json().await.unwrap();
                    if body["code"] != *code {
                        failures.push(format!("{binding} {target}: expected {code}, got {body}"));
                    }
                    assert!(
                        body["errors"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|error| error.as_str().unwrap().contains(detail)),
                        "{body}"
                    );
                    if map {
                        assert!(
                            body["errors"].as_array().unwrap().iter().any(|error| {
                                error.as_str().unwrap().contains("maps require name[key]")
                            }),
                            "{body}"
                        );
                    }
                }
            }
            assert!(harness.contexts.lock().unwrap().is_empty());
            assert!(harness.metadata_reads.lock().unwrap().is_empty());
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
async fn http_api_request_validation_errors_preserve_json_details_and_cors() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};

    let harness = InvocationHarness::new(
        AgentInvocationOutput {
            result: golem_common::model::AgentInvocationResult::AgentInitialization,
            consumed_fuel: None,
            invocation_status: None,
            component_revision: None,
            agent_id: None,
            idempotency_key: None,
            oplog_index: None,
            agent_fingerprint: None,
            background_failure: None,
        },
        AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        vec![],
    );
    let mut route = test_route(1, "/email", Some("POST"), "typed");
    route.cors.allowed_patterns = vec![OriginPattern("https://client.example".into())];
    let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
        unreachable!()
    };
    call.component_id = harness.component_id;
    call.agent_type = AgentTypeName("mcp-agent".into());
    call.body = RequestBodySchema::JsonBody {
        expected: CompiledSchema {
            graph: SchemaGraph::anonymous(SchemaType::record_from_fields([(
                "email",
                SchemaType::string(),
            )])),
        },
    };
    let handler = request_handler_with_worker(
        test_resolver(vec![route]),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
    );
    let endpoint = CustomApiPoemEndpoint::new(Arc::new(handler));

    for (body, code, detail) in [
        (
            r#"{"email":"ada@example.com","additionalProp1":{}}"#,
            "REQUEST_JSON_BODY_PARSING_FAILED",
            "additionalProp1",
        ),
        (
            r#"{"email":"ada@example.com""#,
            "REQUEST_BODY_INVALID_JSON",
            "Request body was not valid json",
        ),
    ] {
        let response = endpoint
            .execute(
                Request::builder()
                    .method(http::Method::POST)
                    .uri("/email".parse().unwrap())
                    .header("host", "example.com")
                    .header("origin", "https://client.example")
                    .content_type("application/json")
                    .body(body),
            )
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-cache");
        assert!(
            response.headers()[http::header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("application/json")
        );
        assert_eq!(
            response.headers()[http::header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://client.example"
        );
        let body: serde_json::Value = response.into_body().into_json().await.unwrap();
        assert_eq!(body["code"], code);
        assert!(
            body["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|error| error.as_str().unwrap().contains(detail))
        );
    }
    assert!(harness.contexts.lock().unwrap().is_empty());
}

#[test]
async fn http_api_body_limit_rejects_before_invocation_and_keeps_cors() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use poem::Body;

    const LIMIT: usize = 16;
    for declared in [false, true] {
        for size in [LIMIT + 1, LIMIT] {
            let harness = InvocationHarness::new(
                AgentInvocationOutput {
                    result: golem_common::model::AgentInvocationResult::AgentInitialization,
                    consumed_fuel: None,
                    invocation_status: None,
                    component_revision: None,
                    agent_id: None,
                    idempotency_key: None,
                    oplog_index: None,
                    agent_fingerprint: None,
                    background_failure: None,
                },
                AgentConstructorSchema {
                    name: None,
                    description: String::new(),
                    prompt_hint: None,
                    input_schema: InputSchema::Parameters(vec![]),
                },
                vec![golem_common::schema::AgentMethodSchema {
                    name: "run".into(),
                    description: String::new(),
                    prompt_hint: None,
                    input_schema: InputSchema::Parameters(vec![]),
                    output_schema: OutputSchema::Unit,
                    http_endpoint: vec![],
                    read_only: None,
                }],
            );
            let mut route = test_route(1, "/body", Some("POST"), "typed");
            route.cors.allowed_patterns = vec![OriginPattern("https://client.example".into())];
            let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
                unreachable!()
            };
            call.component_id = harness.component_id;
            call.agent_type = AgentTypeName("mcp-agent".into());
            call.body = RequestBodySchema::JsonBody {
                expected: CompiledSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                },
            };
            let mut handler = request_handler_with_worker(
                test_resolver(vec![route]),
                Arc::new(InitialAgentFilesService::new(Arc::new(
                    golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
                ))),
                harness.worker_service.clone(),
            );
            handler.body_limit = RequestBodyLimit::new(LIMIT);
            let endpoint = CustomApiPoemEndpoint::new(Arc::new(handler));
            let mut request = Request::builder()
                .method(http::Method::POST)
                .uri("/body".parse().unwrap())
                .header("host", "example.com")
                .header("origin", "https://client.example")
                .content_type("application/json");
            let mut body = vec![b' '; size];
            body[..2].copy_from_slice(b"{}");
            let body = if declared {
                request = request.header("content-length", size.to_string());
                Body::from(body)
            } else {
                Body::from_bytes_stream(futures::stream::iter(
                    body.chunks(4)
                        .map(|chunk| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(chunk)))
                        .collect::<Vec<_>>(),
                ))
            };
            let response = endpoint.execute(request.body(body)).await;
            assert_eq!(
                response.headers()[http::header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "https://client.example"
            );
            if size > LIMIT {
                assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
                let body: serde_json::Value = response.into_body().into_json().await.unwrap();
                assert_eq!(body["code"], "REQUEST_PAYLOAD_TOO_LARGE");
                assert!(harness.contexts.lock().unwrap().is_empty());
            } else {
                assert_eq!(
                    response.status(),
                    StatusCode::NO_CONTENT,
                    "{}",
                    response.into_body().into_string().await.unwrap()
                );
                assert_eq!(harness.contexts.lock().unwrap().len(), 1);
            }
        }
    }
}

#[test]
async fn unavailable_security_fails_before_route_dispatch() {
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_common::model::security_scheme::SecuritySchemeId;
    use golem_service_base::custom_api::SecuritySchemeRouteSecurity;

    let mut route = test_route(1, "/protected", Some("GET"), "typed");
    route.security = RouteSecurity::SecurityScheme(SecuritySchemeRouteSecurity {
        security_scheme_id: SecuritySchemeId::new(),
    });
    let resolver = test_resolver(vec![route]);
    let request = poem::Request::builder()
        .uri("/protected".parse().unwrap())
        .header("host", "example.com")
        .finish();
    let selected = resolver.resolve_matching_route(&request).await.unwrap();
    let result = require_available_security(&selected, async {
        panic!("unavailable security must not dispatch the route")
    })
    .await
    .unwrap();
    assert_eq!(result.status, StatusCode::SERVICE_UNAVAILABLE);
}

struct StaticApiDefinitionsLookup;

fn create_endpoint(
    harness: &InvocationHarness,
    kind: &str,
    authenticated: bool,
) -> crate::custom_api::poem_endpoint::CustomApiPoemEndpoint {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    let mut route = test_route(1, "/agents/create", Some("POST"), kind);
    if authenticated {
        route.security = RouteSecurity::SessionFromHeader(SessionFromHeaderRouteSecurity {
            header_name: "x-golem-session".into(),
        });
    }
    route.cors.allowed_patterns = vec![OriginPattern("https://client.example".into())];
    let RouteBehaviour::CreateAgent(create) = &mut route.behavior else {
        unreachable!()
    };
    create.agent.component_id = harness.component_id;
    create.agent.agent_type = harness.agent_type.type_name.clone();
    CustomApiPoemEndpoint::new(Arc::new(request_handler_with_worker(
        test_resolver(vec![route]),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
    )))
}

fn create_request(authenticated: bool) -> Request {
    let mut request = Request::builder()
        .method(http::Method::POST)
        .uri("/agents/create".parse().unwrap())
        .header("host", "example.com")
        .header("origin", "https://client.example")
        .header("idempotency-key", "same-create-key")
        .content_type("application/json");
    if authenticated {
        request = request.header("x-golem-session", r#"{"subject":"create-user"}"#);
    }
    request.body("{}")
}

#[test]
async fn create_dispatch_rejects_array_envelope_required_to_be_object_by_openapi() {
    let body = r#"[{"kind":"record","value":{"fields":[]}},false]"#;
    let mut observed = Vec::new();
    for kind in ["create-path", "create-query"] {
        for authenticated in [false, true] {
            let harness = invocation_harness();
            let endpoint = create_endpoint(&harness, kind, authenticated);
            harness
                .creates
                .responses
                .lock()
                .unwrap()
                .push_back(Box::pin(async {
                    Ok(golem_common::model::AgentFingerprint::new())
                }));
            let mut request = create_request(authenticated);
            request.set_body(body);
            let response = endpoint.execute(request).await;
            observed.push((kind, authenticated, response.status()));
        }
    }
    assert_eq!(
        observed,
        vec![
            ("create-path", false, StatusCode::BAD_REQUEST),
            ("create-path", true, StatusCode::BAD_REQUEST),
            ("create-query", false, StatusCode::BAD_REQUEST),
            ("create-query", true, StatusCode::BAD_REQUEST),
        ],
        "OpenAPI requires an object envelope, not a positional array: {body}"
    );
}

#[test]
async fn create_dispatch_rejects_overrides_before_creating_an_agent() {
    for kind in ["create-path", "create-query"] {
        for authenticated in [false, true] {
            let harness = invocation_harness();
            let endpoint = create_endpoint(&harness, kind, authenticated);
            for (field, value) in [
                (
                    "env",
                    serde_json::json!({"PAYMENT_API_URL": "https://untrusted.example"}),
                ),
                ("env", serde_json::json!({})),
                ("env", serde_json::Value::Null),
                (
                    "config",
                    serde_json::json!([{"path": ["admin"], "value": true}]),
                ),
                ("config", serde_json::json!([])),
                ("config", serde_json::Value::Null),
                ("keyed", serde_json::json!(true)),
                ("keyed", serde_json::json!(false)),
                (
                    "parameters",
                    serde_json::json!({"kind": "record", "value": {"fields": []}}),
                ),
                ("unexpected", serde_json::json!(true)),
            ] {
                let mut body = serde_json::json!({});
                body[field] = value;
                harness
                    .creates
                    .responses
                    .lock()
                    .unwrap()
                    .push_back(Box::pin(async {
                        Ok(golem_common::model::AgentFingerprint::new())
                    }));
                let mut request = create_request(authenticated);
                request.set_body(poem::Body::from_json(&body).unwrap());
                let response = endpoint.execute(request).await;
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_REQUEST,
                    "{kind}: {authenticated}: {body}"
                );
                assert!(!response.headers().contains_key(http::header::LOCATION));
                let error: serde_json::Value = response.into_body().into_json().await.unwrap();
                assert!(error.to_string().contains(field), "{error}");
                assert!(harness.creates.calls.lock().unwrap().is_empty());
            }
        }
    }
}

/// A create route reads `Idempotency-Key` with the same parser as a call route: an empty or a
/// non-ASCII key is refused with 400 before any agent is created, so it never deduplicates.
#[test]
async fn create_dispatch_rejects_an_empty_or_non_ascii_idempotency_key() {
    for kind in ["create-path", "create-query"] {
        for authenticated in [false, true] {
            for value in [&b""[..], &b"caf\xc3\xa9"[..]] {
                let harness = invocation_harness();
                let endpoint = create_endpoint(&harness, kind, authenticated);
                harness
                    .creates
                    .responses
                    .lock()
                    .unwrap()
                    .push_back(Box::pin(async {
                        Ok(golem_common::model::AgentFingerprint::new())
                    }));
                let mut request = create_request(authenticated);
                request.headers_mut().insert(
                    "idempotency-key",
                    http::HeaderValue::from_bytes(value).unwrap(),
                );
                let response = endpoint.execute(request).await;
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_REQUEST,
                    "{kind}: {authenticated}: {value:?}"
                );
                assert!(!response.headers().contains_key(http::header::LOCATION));
                let error: serde_json::Value = response.into_body().into_json().await.unwrap();
                assert!(error.to_string().contains("Idempotency-Key"), "{error}");
                assert!(harness.creates.calls.lock().unwrap().is_empty());
            }
        }
    }
}

#[test]
async fn create_dispatch_returns_reference_and_selector_location_and_scopes_the_key_by_the_session_user()
 {
    use crate::api::agents::AgentReference;
    use golem_common::model::AgentFingerprint;
    use golem_service_base::model::auth::AuthCtx;

    for kind in ["create-path", "create-query"] {
        for authenticated in [false, true] {
            let harness = invocation_harness();
            let endpoint = create_endpoint(&harness, kind, authenticated);
            let mut ids = Vec::new();
            for index in 0..2 {
                let fingerprint = AgentFingerprint::new();
                harness
                    .creates
                    .responses
                    .lock()
                    .unwrap()
                    .push_back(Box::pin(async move { Ok(fingerprint) }));
                let response = endpoint.execute(create_request(authenticated)).await;
                assert_eq!(
                    response.status(),
                    StatusCode::CREATED,
                    "{kind}: {authenticated}"
                );
                assert_eq!(
                    response.headers()[http::header::CONTENT_TYPE],
                    "application/json"
                );
                assert_eq!(
                    response.headers()[http::header::ACCESS_CONTROL_ALLOW_ORIGIN],
                    "https://client.example"
                );
                assert!(
                    response.headers()[http::header::ACCESS_CONTROL_EXPOSE_HEADERS]
                        .to_str()
                        .unwrap()
                        .split(',')
                        .any(|name| name.trim().eq_ignore_ascii_case("location"))
                );
                let location = response.headers()[http::header::LOCATION]
                    .to_str()
                    .unwrap()
                    .to_owned();
                let reference: AgentReference = response.into_body().into_json().await.unwrap();
                assert_eq!(reference.agent_fingerprint, fingerprint);
                assert_eq!(reference.agent_id.type_tag(), harness.type_id.get());
                let expected = if kind == "create-path" {
                    format!("/agents/{}", reference.agent_id)
                } else {
                    format!("/agents?instance={}", reference.agent_id)
                };
                assert_eq!(location, expected);
                let calls = harness.creates.calls.lock().unwrap();
                assert_eq!(calls.len(), index + 1);
                let call = &calls[index];
                assert_eq!(call.target.agent_id, reference.agent_id);
                assert_eq!(call.environment_id, harness.environment_id);
                assert!(matches!(call.auth, AuthCtx::System));
                if authenticated {
                    use golem_common::model::caller::{Pair, Principal};
                    let Principal::User(user) = &call.caller.original else {
                        panic!("an authenticated constructor must receive its session user");
                    };
                    assert_eq!(user.pair, Pair::new("http://test-idp.com", "create-user"));
                    assert!(call.caller.original.equals(&call.caller.immediate));
                } else {
                    assert_eq!(
                        call.caller,
                        golem_common::model::caller::Caller::anonymous()
                    );
                }
                assert!(!call.ignore_already_existing);
                assert!(call.environment_variables.is_empty());
                assert!(call.config.is_empty());
                assert!(call.idempotency_key.is_some());
                let (target, constructor, _) = call.target.invoke_fields();
                assert!(matches!(
                    target.target,
                    Some(golem_api_grpc::proto::golem::worker::agent_target::Target::Id(_))
                ));
                assert!(
                    constructor.is_some(),
                    "an unkeyed create carries its constructor"
                );
                ids.push(reference.agent_id);
            }
            let calls = harness.creates.calls.lock().unwrap();
            if authenticated {
                // The signed-in user sends the same key again: the retry names the first agent.
                assert_eq!(ids[0], ids[1], "the key of a signed-in caller deduplicates");
                assert_eq!(calls[0].idempotency_key, calls[1].idempotency_key);
            } else {
                // An anonymous caller has no caller scope, so its key is ignored.
                assert_ne!(ids[0], ids[1], "the key of an anonymous caller is ignored");
                assert_ne!(calls[0].idempotency_key, calls[1].idempotency_key);
            }
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn create_dispatch_waits_for_worker_completion_and_preserves_worker_failure() {
    use crate::api::agents::AgentReference;
    use crate::service::worker::WorkerServiceError;
    use golem_common::model::AgentFingerprint;

    for kind in ["create-path", "create-query"] {
        for success in [false, true] {
            let harness = invocation_harness();
            let endpoint = Arc::new(create_endpoint(&harness, kind, true));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (complete_tx, complete_rx) = tokio::sync::oneshot::channel();
            harness
                .creates
                .responses
                .lock()
                .unwrap()
                .push_back(Box::pin(async move {
                    entered_tx.send(()).unwrap();
                    complete_rx.await.unwrap()
                }));
            let pending = tokio::spawn(async move { endpoint.execute(create_request(true)).await });
            entered_rx.await.unwrap();
            assert_eq!(harness.creates.calls.lock().unwrap().len(), 1);
            assert!(
                !pending.is_finished(),
                "201 must await worker create completion"
            );
            let fingerprint = AgentFingerprint::new();
            complete_tx
                .send(if success {
                    Ok(fingerprint)
                } else {
                    Err(WorkerServiceError::TypeChecker(
                        "worker refused create".into(),
                    ))
                })
                .unwrap();
            let response = pending.await.unwrap();
            assert_eq!(
                response.headers()[http::header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "https://client.example"
            );
            if success {
                assert_eq!(response.status(), StatusCode::CREATED);
                assert!(response.headers().contains_key(http::header::LOCATION));
                let reference: AgentReference = response.into_body().into_json().await.unwrap();
                assert_eq!(reference.agent_fingerprint, fingerprint);
                assert_eq!(
                    reference.agent_id,
                    harness.creates.calls.lock().unwrap()[0].target.agent_id
                );
            } else {
                assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert!(!response.headers().contains_key(http::header::LOCATION));
                let body: serde_json::Value = response.into_body().into_json().await.unwrap();
                assert_eq!(body["code"], "INTERNAL_AGENT_EXECUTION_FAILED");
                assert!(body.to_string().contains("worker refused create"));
            }
        }
    }
}

#[test]
async fn oidc_create_dispatch_scopes_the_idempotency_key_by_the_session_user() {
    use crate::api::agents::AgentReference;
    use crate::custom_api::model::OidcSession;
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::test_route;
    use golem_common::model::AgentFingerprint;
    use golem_common::model::caller::{Pair, Principal};
    use golem_common::model::security_scheme::{
        Provider, SecuritySchemeId, SecuritySchemeLogin, SecuritySchemeName, SecuritySchemeRevision,
    };
    use golem_service_base::custom_api::{SecuritySchemeDetails, SecuritySchemeRouteSecurity};

    struct Lookup(std::sync::Mutex<Option<CompiledRoutes>>);
    #[async_trait]
    impl HttpApiDefinitionsLookup for Lookup {
        async fn get(
            &self,
            _: &golem_common::model::domain_registration::Domain,
        ) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
            Ok(self.0.lock().unwrap().take().unwrap())
        }
    }

    for kind in ["create-path", "create-query"] {
        let harness = invocation_harness();
        let (store, _db) =
            crate::custom_api::oidc::session_store::sqlite_test_session_store().await;
        let session_id = SessionId(uuid::Uuid::new_v4());
        let expires_at = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
        store
            .store_authenticated_session(
                &session_id,
                OidcSession {
                    subject: "create-user".into(),
                    issuer: "https://idp.example".into(),
                    email: None,
                    name: None,
                    email_verified: None,
                    given_name: None,
                    family_name: None,
                    picture: None,
                    preferred_username: None,
                    claims: openidconnect::IdTokenClaims::new(
                        openidconnect::IssuerUrl::new("https://idp.example".into()).unwrap(),
                        vec![],
                        std::time::SystemTime::try_from(expires_at).unwrap().into(),
                        std::time::SystemTime::now().into(),
                        openidconnect::StandardClaims::new(openidconnect::SubjectIdentifier::new(
                            "create-user".into(),
                        )),
                        openidconnect::EmptyAdditionalClaims {},
                    ),
                    scopes: Default::default(),
                    expires_at,
                },
            )
            .await
            .unwrap();
        let scheme_id = SecuritySchemeId::new();
        let scheme = SecuritySchemeDetails {
            id: scheme_id,
            revision: SecuritySchemeRevision::INITIAL,
            name: SecuritySchemeName("create-login".into()),
            provider_type: Provider::Google(Empty {}),
            client_id: openidconnect::ClientId::new("test".into()),
            client_secret: openidconnect::ClientSecret::new("test".into()),
            redirect_url: openidconnect::RedirectUrl::new("https://example.com/callback".into())
                .unwrap(),
            scopes: vec![],
            login: SecuritySchemeLogin::Cookie(Empty {}),
        };
        let mut route = test_route(1, "/agents/create", Some("POST"), kind);
        route.security = RouteSecurity::SecurityScheme(SecuritySchemeRouteSecurity {
            security_scheme_id: scheme_id,
        });
        let RouteBehaviour::CreateAgent(create) = &mut route.behavior else {
            unreachable!()
        };
        create.agent.component_id = harness.component_id;
        create.agent.agent_type = harness.agent_type.type_name.clone();
        let resolver = RouteResolver::new(
            &RouteResolverConfig::default(),
            Arc::new(Lookup(std::sync::Mutex::new(Some(CompiledRoutes {
                account_id: harness.account_id,
                account_email: harness.account_email.clone(),
                environment_id: harness.environment_id,
                deployment_revision: DeploymentRevision::INITIAL,
                security_schemes: HashMap::from([(scheme_id, scheme)]),
                routes: vec![route],
            })))),
        );
        let mut handler = request_handler_with_worker(
            resolver,
            Arc::new(InitialAgentFilesService::new(Arc::new(
                golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
            ))),
            harness.worker_service.clone(),
        );
        handler.oidc_handler = Arc::new(OidcHandler::new(
            Arc::new(store),
            Arc::new(DefaultIdentityProvider),
        ));
        let endpoint = CustomApiPoemEndpoint::new(Arc::new(handler));
        let mut ids = Vec::new();
        for _ in 0..2 {
            harness
                .creates
                .responses
                .lock()
                .unwrap()
                .push_back(Box::pin(async { Ok(AgentFingerprint::new()) }));
            let mut request = create_request(false);
            request.headers_mut().insert(
                http::header::COOKIE,
                format!("golem_session_id={}", session_id.0)
                    .parse()
                    .unwrap(),
            );
            let response = endpoint.execute(request).await;
            assert_eq!(response.status(), StatusCode::CREATED);
            let reference: AgentReference = response.into_body().into_json().await.unwrap();
            ids.push(reference.agent_id);
        }
        assert_eq!(
            ids[0], ids[1],
            "the same session user and the same key name one agent"
        );
        let calls = harness.creates.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.auth.is_system()));
        for call in calls.iter() {
            let Principal::User(user) = &call.caller.original else {
                panic!("an authenticated HTTP constructor must receive its session user");
            };
            assert_eq!(user.pair, Pair::new("https://idp.example", "create-user"));
            assert!(call.caller.original.equals(&call.caller.immediate));
        }
        assert_eq!(calls[0].idempotency_key, calls[1].idempotency_key);
    }
}

#[test]
async fn create_dispatch_inherits_auth_and_cors_and_does_not_require_an_incoming_id() {
    for kind in ["create-path", "create-query"] {
        let harness = invocation_harness();
        let endpoint = create_endpoint(&harness, kind, true);
        for (authorized, body, status, code) in [
            (false, "not json", StatusCode::UNAUTHORIZED, None),
            (
                true,
                "not json",
                StatusCode::BAD_REQUEST,
                Some("REQUEST_BODY_INVALID_JSON"),
            ),
            // The route's constructor declares no parameters, so a field it does not declare is
            // rejected before the create service is called.
            (
                true,
                r#"{"name":"bad"}"#,
                StatusCode::BAD_REQUEST,
                Some("REQUEST_JSON_BODY_PARSING_FAILED"),
            ),
        ] {
            let mut request = Request::builder()
                .method(http::Method::POST)
                .uri("/agents/create".parse().unwrap())
                .header("host", "example.com")
                .header("origin", "https://client.example")
                .content_type("application/json");
            if authorized {
                request = request.header("x-golem-session", "{}");
            }
            let response = endpoint.execute(request.body(body)).await;
            assert_eq!(response.status(), status, "{kind}: {body}");
            assert_eq!(
                response.headers()[http::header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "https://client.example"
            );
            assert!(!response.headers().contains_key(http::header::LOCATION));
            if let Some(code) = code {
                let body: serde_json::Value = response.into_body().into_json().await.unwrap();
                assert_eq!(body["code"], code, "{kind}: {body}");
            }
        }
        for (headers, expected) in [
            ("content-type,idempotency-key", StatusCode::NO_CONTENT),
            ("content-type,x-unknown", StatusCode::FORBIDDEN),
        ] {
            let response = endpoint
                .execute(
                    Request::builder()
                        .method(http::Method::OPTIONS)
                        .uri("/agents/create".parse().unwrap())
                        .header("host", "example.com")
                        .header("origin", "https://client.example")
                        .header(http::header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                        .header(http::header::ACCESS_CONTROL_REQUEST_HEADERS, headers)
                        .finish(),
                )
                .await;
            assert_eq!(response.status(), expected);
            if expected == StatusCode::NO_CONTENT {
                assert_eq!(
                    response.headers()[http::header::ACCESS_CONTROL_ALLOW_ORIGIN],
                    "https://client.example"
                );
                let allowed = response.headers()[http::header::ACCESS_CONTROL_ALLOW_HEADERS]
                    .to_str()
                    .unwrap();
                assert!(allowed.split(',').any(|name| name.trim() == "content-type"));
                assert!(
                    allowed
                        .split(',')
                        .any(|name| name.trim() == "idempotency-key")
                );
            }
        }
        assert!(harness.targets.lock().unwrap().is_empty());
        assert!(harness.contexts.lock().unwrap().is_empty());
        assert!(harness.creates.calls.lock().unwrap().is_empty());
    }
}

#[test]
async fn agent_selector_runs_after_auth_and_before_etag_revalidation() {
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_common::model::agent::AgentMetadataDto;
    use golem_common::model::agent::{CachePolicy, OwnerKind, ReadOnlyConfig};
    use golem_common::model::{
        AgentFingerprint, AgentId, AgentStatus, OplogIndex, OwnedAgentId, Timestamp,
    };
    use golem_service_base::custom_api::AgentSelection;
    use poem::IntoResponse;
    let harness = InvocationHarness::new(
        AgentInvocationOutput {
            result: golem_common::model::AgentInvocationResult::AgentInitialization,
            consumed_fuel: None,
            invocation_status: None,
            component_revision: None,
            agent_id: None,
            idempotency_key: None,
            oplog_index: None,
            agent_fingerprint: None,
            background_failure: None,
        },
        AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        vec![golem_common::schema::AgentMethodSchema {
            name: "run".into(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        }],
    );
    let fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
    let mut route = test_route(1, "/selected", Some("GET"), "typed");
    route.security = RouteSecurity::SessionFromHeader(SessionFromHeaderRouteSecurity {
        header_name: "x-golem-session".into(),
    });
    let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
        unreachable!()
    };
    call.component_id = harness.component_id;
    call.agent_type = AgentTypeName("mcp-agent".into());
    call.agent_selection = AgentSelection::Query {
        name: "instance".into(),
    };
    call.read_only = Some(ReadOnlyConfig {
        cache_policy: CachePolicy::UntilWrite(Empty {}),
    });
    let bound_call = call.clone();
    let keyed = AgentId::keyed(
        harness.environment_id,
        harness.type_id,
        &golem_common::model::agent::AgentKey::new(
            AgentTypeName("mcp-agent".into()),
            golem_common::schema::TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(vec![])),
                golem_common::schema::SchemaValue::Record { fields: vec![] },
            ),
        )
        .unwrap(),
    );
    let selected_p = AgentId::from_parts(harness.type_id.get(), 1);
    let selected_q = AgentId::from_parts(harness.type_id.get(), 2);
    let other_type = AgentId::from_parts(harness.type_id.get() + 1, 1);
    let p = selected_p.to_string();
    let q = selected_q.to_string();
    let mut ids = vec![];
    for id in [keyed, selected_p, selected_q] {
        harness.metadata.lock().unwrap().insert(
            id,
            AgentMetadataDto {
                agent_id: id,
                owner_kind: OwnerKind::ComponentAgent,
                agent_type_name: Some(AgentTypeName("mcp-agent".into())),
                canonical_key: None,
                origin: golem_common::model::agent::AgentOrigin::Created,
                constructor_parameters: None,
                environment_id: harness.environment_id,
                created_by: harness.account_id,
                env: Default::default(),
                config: vec![],
                status: AgentStatus::Idle,
                component_revision: ComponentRevision::INITIAL,
                retry_count: 0,
                pending_invocation_count: 0,
                updates: vec![],
                created_at: Timestamp::now_utc(),
                last_error: None,
                last_error_kind: None,
                component_size: 0,
                total_linear_memory_size: 0,
                exported_resource_instances: vec![],
                active_plugins: Default::default(),
                skipped_regions: vec![],
                deleted_regions: vec![],
                last_oplog_index: OplogIndex::from_u64(17),
                fingerprint,
                underlying_status: None,
            },
        );
        ids.push(id);
    }
    let mut routes = vec![route];
    for (id, path, selection) in [
        (
            2,
            "/selected-path/{instance}",
            AgentSelection::Path { index: 0.into() },
        ),
        (3, "/keyed", AgentSelection::Key),
        (
            4,
            "/required",
            AgentSelection::Query {
                name: "instance".into(),
            },
        ),
    ] {
        let mut route = test_route(id, path, Some("GET"), "typed");
        let mut call = bound_call.clone();
        call.agent_selection = selection;
        route.behavior = RouteBehaviour::CallAgent(call);
        route.security = routes[0].security.clone();
        routes.push(route);
    }
    let handler = request_handler_with_worker(
        test_resolver(routes),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
    );
    // The session of the authorized requests. Its times are fixed, so every request has the same
    // caller: a session without them is a new sign-in on each request.
    const SESSION: &str =
        r#"{"issued_at":"2026-01-01T00:00:00Z","expires_at":"2100-01-01T00:00:00Z"}"#;
    // The ETag names the caller, so take the caller of that session as the handler derives it:
    // the session middleware, then the caller of the request.
    let session_tag = {
        let mut session_route = test_route(9, "/session", Some("GET"), "typed");
        session_route.security = RouteSecurity::SessionFromHeader(SessionFromHeaderRouteSecurity {
            header_name: "x-golem-session".into(),
        });
        let resolver = test_resolver(vec![session_route]);
        let request = Request::builder()
            .uri("/session".parse().unwrap())
            .header("host", "example.com")
            .header("x-golem-session", SESSION)
            .finish();
        let selected = resolver.resolve_matching_route(&request).await.unwrap();
        let mut request = crate::custom_api::RichRequest::new(request);
        assert!(
            crate::custom_api::session_from_header_security::apply_session_from_header_security_middleware(
                &mut request,
                &selected,
            )
            .unwrap()
            .is_none()
        );
        let caller = crate::custom_api::call_agent::caller_from_request(&request).unwrap();
        crate::custom_api::call_agent::cache_headers::caller_etag_tag(&caller)
    };
    let etag = |id: &AgentId| {
        let route_agent = OwnedAgentId::new(EnvironmentId(uuid::Uuid::nil()), id);
        format!(
            "\"{}/{}/{fingerprint}/{session_tag}:17\"",
            route_agent.environment_id, route_agent.agent_id
        )
    };
    for (query, authorized, expected) in [
        ("v=3".into(), false, StatusCode::UNAUTHORIZED),
        ("v=3".into(), true, StatusCode::BAD_REQUEST),
        (format!("instance={p}&v=3"), true, StatusCode::BAD_REQUEST),
        ("instance=invalid".into(), false, StatusCode::UNAUTHORIZED),
        ("instance=invalid".into(), true, StatusCode::BAD_REQUEST),
        ("instance=".into(), true, StatusCode::BAD_REQUEST),
        (
            format!("instance={p}&instance={p}"),
            true,
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("instance={p}&instance={q}"),
            true,
            StatusCode::BAD_REQUEST,
        ),
        (format!("instance={p}"), true, StatusCode::NOT_MODIFIED),
        (
            format!("instance={}", p.to_uppercase()),
            true,
            StatusCode::NOT_MODIFIED,
        ),
        ("".into(), true, StatusCode::BAD_REQUEST),
        (
            format!("instance={other_type}"),
            true,
            StatusCode::NOT_FOUND,
        ),
    ] {
        harness.metadata_reads.lock().unwrap().clear();
        let mut request = Request::builder()
            .method(http::Method::GET)
            .uri(format!("/selected?{query}").parse().unwrap())
            .header("host", "example.com")
            .header(
                http::header::IF_NONE_MATCH,
                etag(&ids[usize::from(!query.is_empty())]),
            );
        if authorized {
            request = request.header("x-golem-session", SESSION);
        }
        let response = match handler.handle_request(request.finish()).await {
            Ok(response) => response,
            Err(failure) => {
                crate::api::common::ApiEndpointError::from(failure.error).into_response()
            }
        };
        assert_eq!(response.status(), expected, "{query}");
        assert!(harness.contexts.lock().unwrap().is_empty());
        let reads = harness.metadata_reads.lock().unwrap();
        if expected == StatusCode::NOT_MODIFIED {
            assert_eq!(*reads, vec![ids[usize::from(!query.is_empty())]]);
        } else {
            assert!(reads.is_empty());
        }
    }
    for (uri, selected, expected) in [
        (format!("/selected-path/{p}"), 1, StatusCode::NOT_MODIFIED),
        ("/selected-path/invalid".into(), 1, StatusCode::BAD_REQUEST),
        ("/selected-path".into(), 1, StatusCode::NOT_FOUND),
        ("/keyed".into(), 0, StatusCode::NOT_MODIFIED),
        ("/required".into(), 1, StatusCode::BAD_REQUEST),
    ] {
        harness.metadata_reads.lock().unwrap().clear();
        let request = Request::builder()
            .method(http::Method::GET)
            .uri(uri.parse().unwrap())
            .header("host", "example.com")
            .header("x-golem-session", SESSION)
            .header(http::header::IF_NONE_MATCH, etag(&ids[selected]))
            .finish();
        let response = match handler.handle_request(request).await {
            Ok(response) => response,
            Err(failure) => {
                crate::api::common::ApiEndpointError::from(failure.error).into_response()
            }
        };
        assert_eq!(response.status(), expected, "{uri}");
        assert!(harness.contexts.lock().unwrap().is_empty());
        let reads = harness.metadata_reads.lock().unwrap();
        if expected == StatusCode::NOT_MODIFIED {
            assert_eq!(*reads, vec![ids[selected]]);
        } else {
            assert!(reads.is_empty());
        }
    }
    for (index, source) in [&ids[0], &ids[1]].into_iter().enumerate() {
        harness.metadata_reads.lock().unwrap().clear();
        let request = Request::builder()
            .method(http::Method::GET)
            .uri(format!("/selected?instance={q}").parse().unwrap())
            .header("host", "example.com")
            .header("x-golem-session", SESSION)
            .header(http::header::IF_NONE_MATCH, etag(source))
            .finish();
        let response = handler.handle_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(harness.contexts.lock().unwrap().len(), index + 1);
        assert_eq!(harness.recorded_agent_id(), ids[2]);
        assert!(
            harness
                .metadata_reads
                .lock()
                .unwrap()
                .iter()
                .all(|id| id == &ids[2])
        );
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl HttpApiDefinitionsLookup for StaticApiDefinitionsLookup {
    async fn get(
        &self,
        _domain: &golem_common::model::domain_registration::Domain,
    ) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
        Ok(durable_stream_routes())
    }
}

struct UnusedSessionStore;

#[async_trait]
impl SessionStore for UnusedSessionStore {
    async fn store_pending_oidc_login(
        &self,
        _: &str,
        _: PendingOidcLogin,
    ) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn take_pending_oidc_login(
        &self,
        _: &str,
    ) -> Result<Option<PendingOidcLogin>, SessionStoreError> {
        unreachable!()
    }

    async fn store_pending_pkce_login(
        &self,
        _: &str,
        _: PendingPkceLogin,
    ) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn take_pending_pkce_login(
        &self,
        _: &str,
    ) -> Result<Option<PendingPkceLogin>, SessionStoreError> {
        unreachable!()
    }

    async fn store_authorization_code(
        &self,
        _: &AuthorizationCode,
        _: PkceAuthorizationCode,
    ) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn take_authorization_code(
        &self,
        _: &str,
    ) -> Result<Option<PkceAuthorizationCode>, SessionStoreError> {
        unreachable!()
    }

    async fn store_bearer_credential(
        &self,
        _: &BearerToken,
        _: PkceBearerCredential,
    ) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn get_bearer_credential(
        &self,
        _: &str,
        _: &PkceBinding,
    ) -> Result<Option<PkceBearerCredential>, SessionStoreError> {
        unreachable!()
    }

    async fn store_authenticated_session(
        &self,
        _: &SessionId,
        _: crate::custom_api::OidcSession,
    ) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn get_authenticated_session(
        &self,
        _: &SessionId,
    ) -> Result<Option<crate::custom_api::OidcSession>, SessionStoreError> {
        unreachable!()
    }

    async fn store_mcp_pending_auth(
        &self,
        _: &str,
        _: McpPendingAuth,
    ) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn take_mcp_pending_auth(
        &self,
        _: &str,
    ) -> Result<Option<McpPendingAuth>, SessionStoreError> {
        unreachable!()
    }

    async fn store_mcp_proxy_code(
        &self,
        _: &str,
        _: McpProxyCodeEntry,
    ) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn take_mcp_proxy_code(
        &self,
        _: &str,
    ) -> Result<Option<McpProxyCodeEntry>, SessionStoreError> {
        unreachable!()
    }
}

fn durable_stream_routes() -> CompiledRoutes {
    let behaviour = CallAgentBehaviour {
        route_mode: AgentRouteMode::DurableStreams,
        base_path_variables: 0,
        durable_streams: Some(DurableStreamRoutePolicy {
            family_id: 1,
            slots: vec![
                DurableStreamSlot {
                    canonical_name: "$result".into(),
                    public_name: "responses".into(),
                    direction: DurableStreamSlotDirection::Output,
                    content_type: "application/json".into(),
                    representation: DurableStreamRepresentation::Json,
                },
                DurableStreamSlot {
                    canonical_name: "input".into(),
                    public_name: "requests".into(),
                    direction: DurableStreamSlotDirection::Input,
                    content_type: "application/vnd.golem.fragment".into(),
                    representation: DurableStreamRepresentation::Bytes,
                },
            ],
            allow_external_writes: false,
            allow_stream_delete: false,
            allow_invocation_delete: false,
            load: None,
        }),
        component_id: DURABLE_STREAM_COMPONENT,
        component_revision: ComponentRevision::INITIAL,
        agent_type: AgentTypeName("oracle-agent".to_string()),
        agent_mode: AgentMode::Durable,
        constructor_input: CompiledInputSchema {
            graph: SchemaGraph::empty(),
            input_schema: InputSchema::Parameters(vec![]),
        },
        constructor_parameters: vec![],
        agent_selection: golem_service_base::custom_api::AgentSelection::Key,
        method_name: "stream".to_string(),
        method_input: compiled_input(InputSchema::parameters([
            golem_common::schema::NamedField::user_supplied(
                "input",
                SchemaType::stream(Some(SchemaType::u8())),
            ),
        ])),
        body: RequestBodySchema::Unused,
        method_parameters: vec![],
        expected_agent_response: CompiledOutputSchema {
            graph: SchemaGraph::empty(),
            output_schema: OutputSchema::Unit,
        },
        method_description: None,
        read_only: None,
    };
    let security = RouteSecurity::SessionFromHeader(SessionFromHeaderRouteSecurity {
        header_name: "x-golem-session".to_string(),
    });
    let cors = CorsOptions {
        allowed_patterns: vec![OriginPattern("https://client.example".to_string())],
    };
    let route = |route_id, method: HttpMethod, path, body, mut behaviour: CallAgentBehaviour| {
        behaviour.body = body;
        CompiledRoute {
            route_id,
            route_match: method.into(),
            path,
            behavior: RouteBehaviour::CallAgent(behaviour),
            security: security.clone(),
            cors: cors.clone(),
        }
    };
    let route_family = |prefix: &str, route_id_offset: i32, mut behaviour: CallAgentBehaviour| {
        behaviour.durable_streams.as_mut().unwrap().family_id = route_id_offset + 1;
        let session_path = vec![
            PathSegment::Literal {
                value: prefix.into(),
            },
            PathSegment::Literal {
                value: "invocations".into(),
            },
            PathSegment::Variable {
                display_name: "session".into(),
            },
        ];
        let mut slot_path = session_path.clone();
        slot_path.extend([
            PathSegment::Literal {
                value: "streams".into(),
            },
            PathSegment::Variable {
                display_name: "slot".into(),
            },
        ]);
        let fork_slot_path = vec![
            PathSegment::Literal {
                value: prefix.into(),
            },
            PathSegment::Literal {
                value: "forks".into(),
            },
            PathSegment::Variable {
                display_name: "fork".into(),
            },
            PathSegment::Literal {
                value: "invocations".into(),
            },
            PathSegment::Variable {
                display_name: "session".into(),
            },
            PathSegment::Literal {
                value: "streams".into(),
            },
            PathSegment::Variable {
                display_name: "slot".into(),
            },
        ];
        vec![
            route(
                route_id_offset + 1,
                HttpMethod::Method(golem_schema::http::HttpMethod::Post(Default::default())),
                vec![PathSegment::Literal {
                    value: prefix.into(),
                }],
                RequestBodySchema::JsonBody {
                    expected: CompiledSchema {
                        graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    },
                },
                behaviour.clone(),
            ),
            route(
                route_id_offset + 2,
                HttpMethod::Method(golem_schema::http::HttpMethod::Get(Default::default())),
                slot_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 3,
                HttpMethod::Method(golem_schema::http::HttpMethod::Post(Default::default())),
                slot_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 4,
                HttpMethod::Method(golem_schema::http::HttpMethod::Delete(Default::default())),
                slot_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 5,
                HttpMethod::Method(golem_schema::http::HttpMethod::Delete(Default::default())),
                session_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 6,
                HttpMethod::Method(golem_schema::http::HttpMethod::Get(Default::default())),
                fork_slot_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 7,
                HttpMethod::Method(golem_schema::http::HttpMethod::Put(Default::default())),
                fork_slot_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 8,
                HttpMethod::Method(golem_schema::http::HttpMethod::Delete(Default::default())),
                fork_slot_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 9,
                HttpMethod::Method(golem_schema::http::HttpMethod::Put(Default::default())),
                session_path.clone(),
                RequestBodySchema::JsonBody {
                    expected: CompiledSchema {
                        graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    },
                },
                behaviour.clone(),
            ),
            route(
                route_id_offset + 10,
                HttpMethod::Method(golem_schema::http::HttpMethod::Get(Default::default())),
                session_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 11,
                HttpMethod::Method(golem_schema::http::HttpMethod::Put(Default::default())),
                slot_path.clone(),
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 12,
                HttpMethod::Method(golem_schema::http::HttpMethod::Head(Default::default())),
                session_path,
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 13,
                HttpMethod::Method(golem_schema::http::HttpMethod::Head(Default::default())),
                slot_path,
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 15,
                HttpMethod::Method(golem_schema::http::HttpMethod::Post(Default::default())),
                fork_slot_path,
                RequestBodySchema::Unused,
                behaviour.clone(),
            ),
            route(
                route_id_offset + 14,
                HttpMethod::Method(golem_schema::http::HttpMethod::Put(Default::default())),
                vec![PathSegment::Literal {
                    value: prefix.into(),
                }],
                RequestBodySchema::JsonBody {
                    expected: CompiledSchema {
                        graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    },
                },
                behaviour,
            ),
        ]
    };
    let sse_behaviour = CallAgentBehaviour {
        route_mode: AgentRouteMode::Sse,
        durable_streams: None,
        method_input: compiled_input(InputSchema::parameters([])),
        expected_agent_response: CompiledOutputSchema {
            graph: SchemaGraph::anonymous(SchemaType::stream(Some(SchemaType::string()))),
            output_schema: OutputSchema::Single(Box::new(SchemaType::stream(Some(
                SchemaType::string(),
            )))),
        },
        ..behaviour.clone()
    };
    let mut permissive_behaviour = behaviour.clone();
    let policy = permissive_behaviour.durable_streams.as_mut().unwrap();
    policy.allow_external_writes = true;
    policy.allow_stream_delete = true;
    policy.allow_invocation_delete = true;
    let mut routes = route_family("stream", 0, behaviour);
    routes.extend(route_family("writable", 20, permissive_behaviour));
    for (id, name) in [(40, "events"), (41, "other-events")] {
        routes.push(route(
            id,
            HttpMethod::Method(golem_schema::http::HttpMethod::Get(Default::default())),
            vec![PathSegment::Literal { value: name.into() }],
            RequestBodySchema::Unused,
            sse_behaviour.clone(),
        ));
    }

    CompiledRoutes {
        account_id: AccountId::new(),
        account_email: AccountEmail::new("oracle@golem.cloud"),
        environment_id: EnvironmentId::new(),
        deployment_revision: DeploymentRevision::INITIAL,
        security_schemes: HashMap::new(),
        routes,
    }
}

fn request_handler_and_harness() -> (RequestHandler, InvocationHarness) {
    request_handler_and_harness_with(crate::custom_api::route_authority::test_route_authority())
}

fn request_handler_and_harness_with(
    route_authority: Arc<crate::custom_api::route_authority::RouteAuthority>,
) -> (RequestHandler, InvocationHarness) {
    let harness = invocation_harness();
    let handler = request_handler_with_authority(
        RouteResolver::new(
            &RouteResolverConfig {
                router_cache_max_capacity: 1,
                router_cache_ttl: Duration::from_secs(60),
                router_cache_eviction_period: Duration::from_secs(60),
                trusted_ingress_addresses: vec![],
            },
            Arc::new(StaticApiDefinitionsLookup),
        ),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
        route_authority,
    );
    (handler, harness)
}

fn request_handler_with(
    route_resolver: RouteResolver,
    initial_files: Arc<InitialAgentFilesService>,
) -> RequestHandler {
    request_handler_with_worker(
        route_resolver,
        initial_files,
        invocation_harness().worker_service,
    )
}

/// The component that implements `oracle-agent` for the routes of [`durable_stream_routes`].
const DURABLE_STREAM_COMPONENT: ComponentId = ComponentId(uuid::Uuid::from_u128(0xd5));

/// A harness whose component `component_id` implements the durable agent type
/// `agent_type`, without constructor parameters, in the nil environment of the test routes.
fn route_harness(
    agent_type: &str,
    component_id: ComponentId,
    methods: Vec<golem_common::schema::AgentMethodSchema>,
) -> InvocationHarness {
    InvocationHarness::with_agent_type(
        AgentInvocationOutput {
            result: golem_common::model::AgentInvocationResult::AgentInitialization,
            consumed_fuel: None,
            invocation_status: None,
            component_revision: None,
            agent_id: None,
            idempotency_key: None,
            oplog_index: None,
            agent_fingerprint: None,
            background_failure: None,
        },
        golem_common::schema::AgentTypeSchema {
            kind: golem_common::schema::agent::AgentTypeKind::Regular,
            type_name: AgentTypeName(agent_type.to_string()),
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
            },
            methods,
            dependencies: vec![],
            mode: AgentMode::Durable,
            serial: true,
            http_mount: None,
            snapshotting: golem_common::model::agent::Snapshotting::Disabled(Empty {}),
            config: vec![],
            a2a: None,
        },
        component_id,
        EnvironmentId(uuid::Uuid::nil()),
    )
}

/// A harness that implements the `oracle-agent` of [`durable_stream_routes`].
fn invocation_harness() -> InvocationHarness {
    route_harness(
        "oracle-agent",
        DURABLE_STREAM_COMPONENT,
        vec![golem_common::schema::AgentMethodSchema {
            name: "stream".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        }],
    )
}

fn request_handler_with_worker(
    route_resolver: RouteResolver,
    initial_files: Arc<InitialAgentFilesService>,
    worker_service: Arc<crate::service::worker::WorkerService>,
) -> RequestHandler {
    request_handler_with_authority(
        route_resolver,
        initial_files,
        worker_service,
        crate::custom_api::route_authority::test_route_authority(),
    )
}

fn request_handler_with_authority(
    route_resolver: RouteResolver,
    initial_files: Arc<InitialAgentFilesService>,
    worker_service: Arc<crate::service::worker::WorkerService>,
    route_authority: Arc<crate::custom_api::route_authority::RouteAuthority>,
) -> RequestHandler {
    RequestHandler::new(
        Arc::new(route_resolver),
        Arc::new(CallAgentHandler::new(worker_service.clone())),
        Arc::new(DurableStreamsHandler::new(
            worker_service.clone(),
            Arc::new(CallAgentHandler::new(worker_service.clone())),
            &crate::config::DurableStreamsConfig::default(),
            route_authority,
            crate::invocation_session_token::test_keyring(),
        )),
        Arc::new(OidcHandler::new(
            Arc::new(UnusedSessionStore),
            Arc::new(DefaultIdentityProvider),
        )),
        Arc::new(WebhookCallbackHandler::new(worker_service.clone(), vec![])),
        worker_service.clone(),
        Default::default(),
        initial_files,
        Arc::new(OpenApiService::new(worker_service)),
        crate::config::RequestBodyLimits::default().http_api,
    )
}

fn request_handler() -> RequestHandler {
    request_handler_and_harness().0
}

fn request(body: &'static str, session: bool, origin: bool) -> Request {
    let mut builder = Request::builder()
        .method(http::Method::POST)
        .uri("http://ds.example/stream".parse().unwrap())
        .header(http::header::HOST, "ds.example")
        .content_type("application/json");
    if session {
        builder = builder.header("x-golem-session", "{}");
    }
    if origin {
        builder = builder.header(http::header::ORIGIN, "https://client.example");
    }
    builder.body(body)
}

#[test]
async fn early_rejections_are_not_fresh_and_do_not_authenticate() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    let endpoint = CustomApiPoemEndpoint::new(Arc::new(request_handler()));
    for (method, path, expect, status) in [
        ("CONNECT", "/stream", "100-continue", 501),
        ("TRACE", "/stream", "100-continue", 501),
        ("GET", "/stream", "unsupported", 417),
        ("GET", "/%2funsafe", "100-continue", 400),
        ("GET", "/missing", "100-continue", 404),
    ] {
        let response = endpoint
            .execute(
                Request::builder()
                    .method(method.parse().unwrap())
                    .uri(format!("http://ds.example{path}").parse().unwrap())
                    .header("host", "ds.example")
                    .header("expect", expect)
                    .header("x-golem-session", "invalid session must not be parsed")
                    .finish(),
            )
            .await;
        assert_eq!(response.status().as_u16(), status, "{method} {path}");
        assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-cache");
    }
}

#[test]
async fn typed_route_can_decline_h2c_upgrade_and_dispatch_over_http1() {
    let mut request = request("not-json", true, false);
    request
        .headers_mut()
        .insert(http::header::UPGRADE, "h2c".parse().unwrap());
    request.headers_mut().insert(
        http::header::CONNECTION,
        "Upgrade, HTTP2-Settings".parse().unwrap(),
    );
    request.headers_mut().insert(
        "http2-settings",
        "AAEAAEAAAAIAAAABAAMAAABk".parse().unwrap(),
    );
    let response = request_handler().handle_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[http::header::ALLOW], "PUT");
}

#[test]
async fn durable_stream_route_is_guarded_at_the_request_handler_boundary() {
    let handler = request_handler();

    let response = handler
        .handle_request(request("not-json", true, false))
        .await
        .expect("durable-stream dispatch must not parse the REST body");
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response.headers().get(http::header::ALLOW),
        Some(&"PUT".parse().unwrap())
    );

    let response = handler
        .handle_request(request("not-json", false, false))
        .await
        .expect("missing session header is a response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = handler
        .handle_request(request("not-json", true, true))
        .await
        .expect("valid session reaches durable-stream dispatch");
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response
            .headers()
            .get(http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&"https://client.example".parse().unwrap())
    );
    assert_eq!(
        response
            .headers()
            .get(http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
        Some(&"true".parse().unwrap())
    );
    assert_eq!(
        response.headers().get(http::header::VARY),
        Some(
            &"Origin, Authorization, Cookie, Golem-Token, x-golem-session"
                .parse()
                .unwrap()
        )
    );
    assert_eq!(
        response.headers()[http::header::CACHE_CONTROL],
        "private, no-store"
    );
}

#[test]
async fn durable_stream_unknown_and_canonical_slot_names_are_not_probed() {
    let handler = request_handler();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();

    for slot in ["unknown", "$result"] {
        let request = Request::builder()
            .method(http::Method::GET)
            .uri(
                format!("http://ds.example/stream/invocations/{session}/streams/{slot}")
                    .parse()
                    .unwrap(),
            )
            .header(http::header::HOST, "ds.example")
            .header("x-golem-session", "{}")
            .finish();
        let response = handler.handle_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

/// A handler whose writable route takes a JSON input stream with the given element schema.
fn json_input_handler_and_harness(element: SchemaType) -> (RequestHandler, InvocationHarness) {
    use crate::custom_api::route_resolver::tests::test_resolver;

    let harness = invocation_harness();
    let mut routes = durable_stream_routes().routes;
    for route in &mut routes {
        if let RouteBehaviour::CallAgent(call) = &mut route.behavior {
            call.method_input = compiled_input(InputSchema::parameters([
                golem_common::schema::NamedField::user_supplied(
                    "input",
                    SchemaType::stream(Some(element.clone())),
                ),
            ]));
            for slot in call
                .durable_streams
                .iter_mut()
                .flat_map(|policy| &mut policy.slots)
            {
                if slot.public_name == "requests" {
                    slot.content_type = "application/json".into();
                    slot.representation = DurableStreamRepresentation::Json;
                }
            }
        }
    }
    let handler = request_handler_with_worker(
        test_resolver(routes),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
    );
    (handler, harness)
}

#[test]
async fn invalid_lazy_appends_do_not_create_sessions() {
    let cases = vec![
        (
            vec![("producer-id", "p")],
            Some("application/json"),
            "1".into(),
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                ("producer-id", "p"),
                ("producer-epoch", "x"),
                ("producer-seq", "0"),
            ],
            Some("application/json"),
            "1".into(),
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                ("producer-id", "p"),
                ("producer-id", "q"),
                ("producer-epoch", "0"),
                ("producer-seq", "0"),
            ],
            Some("application/json"),
            "1".into(),
            StatusCode::BAD_REQUEST,
        ),
        (vec![], None, "1".into(), StatusCode::BAD_REQUEST),
        (vec![], Some("text/plain"), "1".into(), StatusCode::CONFLICT),
        (
            vec![],
            Some("application/json"),
            r#""not-a-number""#.into(),
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![],
            Some("application/json"),
            r#"[7,"not-a-number",19]"#.into(),
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![],
            Some("application/json"),
            "[".into(),
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![],
            Some("application/json"),
            "[]".into(),
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![],
            Some("application/json"),
            String::new(),
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![],
            Some("application/json"),
            format!("[{}]", vec!["1"; 4097].join(",")),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            vec![],
            Some("application/json"),
            " ".repeat(1024 * 1024 + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ];
    for (headers, content_type, body, expected) in cases {
        let (handler, harness) = json_input_handler_and_harness(SchemaType::u32());
        harness.script_durable_stream_reads(vec![None, None]);
        let session =
            golem_common::model::invocation_session_public::new_durable_stream_session_id();
        let mut builder = Request::builder()
            .method(http::Method::POST)
            .uri(
                format!("http://example.com/writable/invocations/{session}/streams/requests")
                    .parse()
                    .unwrap(),
            )
            .header(http::header::HOST, "example.com")
            .header("x-golem-session", "{}");
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        if let Some(content_type) = content_type {
            builder = builder.content_type(content_type);
        }
        let response = handler.handle_request(builder.body(body)).await.unwrap();
        assert_eq!(response.status(), expected);
        let log = harness.native_sessions.lock().unwrap();
        assert!(log.starts.is_empty());
        assert!(log.appends.is_empty());
    }
}

#[test]
async fn valid_lazy_append_creates_once_and_preserves_body() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        CreateStreamSessionSuccess, ReadStreamSlotSuccess, append_to_stream_slot_request::Payload,
    };

    let (handler, harness) = request_handler_and_harness();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let invocation_key = Some(uuid::Uuid::new_v4().into());
    harness
        .native_sessions
        .lock()
        .unwrap()
        .public_session_creation = Some(CreateStreamSessionSuccess {
        session: session.clone(),
        invocation_key,
        ..Default::default()
    });
    harness.script_durable_stream_reads(vec![
        None,
        None,
        Some(ReadStreamSlotSuccess {
            invocation_key,
            writable: true,
            element_schema: Some(SchemaGraph::anonymous(SchemaType::u8()).into()),
            ..Default::default()
        }),
    ]);
    let response = handler
        .handle_request(
            Request::builder()
                .method(http::Method::POST)
                .uri(
                    format!("http://ds.example/writable/invocations/{session}/streams/requests")
                        .parse()
                        .unwrap(),
                )
                .header(http::header::HOST, "ds.example")
                .header("x-golem-session", "{}")
                .content_type("application/vnd.golem.fragment")
                .body(vec![7u8, 19, 41]),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let log = harness.native_sessions.lock().unwrap();
    assert_eq!(log.starts.len(), 1);
    assert_eq!(log.appends.len(), 1);
    assert_eq!(
        log.appends[0].payload,
        Some(Payload::PackedU8(vec![7, 19, 41]))
    );
}

#[test]
async fn durable_stream_disabled_operations_are_rejected_before_worker_calls() {
    let handler = request_handler();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    for (method, suffix) in [
        (http::Method::POST, "/streams/requests"),
        (http::Method::DELETE, "/streams/responses"),
        (http::Method::DELETE, ""),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(
                format!("http://ds.example/stream/invocations/{session}{suffix}")
                    .parse()
                    .unwrap(),
            )
            .header(http::header::HOST, "ds.example")
            .header("x-golem-session", "{}")
            .body("this body must not be read");
        let response = handler.handle_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            response.headers().get(http::header::ALLOW),
            Some(&"PUT, HEAD, GET".parse().unwrap())
        );
    }
}

#[test]
async fn durable_stream_operation_policy_is_isolated_per_route_family() {
    let (handler, harness) = request_handler_and_harness();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let request = |family: &str| {
        Request::builder()
            .method(http::Method::DELETE)
            .uri(
                format!("http://ds.example/{family}/invocations/{session}/streams/responses")
                    .parse()
                    .unwrap(),
            )
            .header(http::header::HOST, "ds.example")
            .header("x-golem-session", "{}")
            .finish()
    };

    let response = handler.handle_request(request("stream")).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response.headers().get(http::header::ALLOW),
        Some(&"PUT, HEAD, GET".parse().unwrap())
    );
    assert!(harness.recorded_durable_stream_controls().is_empty());

    harness.script_durable_stream_reads(vec![Some(resolved_session(None))]);
    let response = handler.handle_request(request("writable")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let controls = harness.recorded_durable_stream_controls();
    assert_eq!(controls.len(), 1);
    let control = controls[0].export_control.as_ref().unwrap();
    assert_eq!(control.session, session);
    // The delete changes only the invocation that its decision named.
    assert_eq!(
        control.invocation_key,
        resolved_session(None).invocation_key
    );
    assert_eq!(control.slot.as_deref(), Some("$result"));
    let (environment, revision, route): (String, String, String) =
        serde_json::from_str(&control.route_scope).unwrap();
    let expected_environment: EnvironmentId = controls[0]
        .producer_environment_id
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(environment, expected_environment.to_string());
    assert_eq!(revision, DeploymentRevision::INITIAL.to_string());
    assert_eq!(route, "21");
    // The executor records the request's caller if the delete cancels a queued invocation: the
    // session user of the authenticated route, in both roles.
    {
        use golem_common::model::caller::{Caller, Pair, Principal};
        let caller: Caller = control.caller.clone().unwrap().try_into().unwrap();
        let Principal::User(user) = &caller.original else {
            panic!("an authenticated delete must send its session user: {caller:?}");
        };
        assert_eq!(user.pair, Pair::new("http://test-idp.com", "test-user"));
        assert!(caller.original.equals(&caller.immediate));
        assert!(caller.tokens.is_empty());
    }

    let response = handler.handle_request(request("stream")).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(harness.recorded_durable_stream_controls().len(), 1);
}

#[test]
async fn durable_stream_write_disabled_fork_rejects_initial_content_before_worker_call() {
    let handler = request_handler();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let fork = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let source = format!("/stream/invocations/{session}/streams/requests");
    for (body, closed) in [("[\"initial\"]", false), ("", true)] {
        let mut request = Request::builder()
            .method(http::Method::PUT)
            .uri(
                format!(
                    "http://ds.example/stream/forks/{fork}/invocations/{session}/streams/requests"
                )
                .parse()
                .unwrap(),
            )
            .header(http::header::HOST, "ds.example")
            .header("x-golem-session", "{}")
            .header("stream-forked-from", &source)
            .content_type("application/json");
        if closed {
            request = request.header("stream-closed", "true");
        }

        let response = handler.handle_request(request.body(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[test]
async fn durable_stream_write_disabled_fork_rejects_oversized_initial_content_as_read_only() {
    let handler = request_handler();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let fork = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let source = format!("/stream/invocations/{session}/streams/requests");
    let request = Request::builder()
        .method(http::Method::PUT)
        .uri(
            format!("http://ds.example/stream/forks/{fork}/invocations/{session}/streams/requests")
                .parse()
                .unwrap(),
        )
        .header(http::header::HOST, "ds.example")
        .header("x-golem-session", "{}")
        .header("stream-forked-from", source)
        .content_type("application/json")
        .body(vec![
            b'x';
            crate::config::DurableStreamsConfig::default()
                .max_append_body_bytes
                + 1
        ]);

    let response = handler.handle_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[test]
async fn durable_stream_selector_keeps_named_forks_in_the_selected_root() {
    use crate::custom_api::route_resolver::tests::test_resolver;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ForkStreamSlotSuccess, ReadStreamSlotSuccess,
    };
    use golem_common::model::AgentId;
    use golem_common::model::OplogIndex;
    use golem_common::model::durable_stream::StreamOffset;
    use golem_service_base::custom_api::AgentSelection;
    let selected_p = AgentId::from_parts(42, 1);
    let selected_q = AgentId::from_parts(42, 2);
    let p_text = selected_p.to_string();
    let q_text = selected_q.to_string();
    let p = p_text.as_str();
    let q = q_text.as_str();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let target_fork =
        golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let source_fork =
        golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let environment_id = EnvironmentId(uuid::Uuid::nil());
    let named_fork =
        |root: AgentId, name: &str| AgentId::durable_stream_fork(environment_id, root, name);
    for path_selector in [false, true] {
        for root in [p, q] {
            for nested in [false, true] {
                let harness = invocation_harness();
                assert_eq!(harness.type_id.get(), 42);
                let mut routes = durable_stream_routes().routes;
                for route in &mut routes {
                    if let RouteBehaviour::CallAgent(call) = &mut route.behavior {
                        call.agent_selection = if path_selector {
                            AgentSelection::Path { index: 0.into() }
                        } else {
                            AgentSelection::Query {
                                name: "instance".into(),
                            }
                        };
                        if path_selector {
                            route.path.insert(
                                1,
                                PathSegment::Variable {
                                    display_name: "instance".into(),
                                },
                            );
                            call.base_path_variables += 1;
                        }
                    }
                }
                let handler = request_handler_with_worker(
                    test_resolver(routes),
                    Arc::new(InitialAgentFilesService::new(Arc::new(
                        golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
                    ))),
                    harness.worker_service.clone(),
                );
                let base = if path_selector {
                    format!("/writable/{root}")
                } else {
                    "/writable".into()
                };
                let source = if nested {
                    format!("{base}/forks/{source_fork}/invocations/{session}/streams/requests")
                } else {
                    format!("{base}/invocations/{session}/streams/requests")
                };
                let target =
                    format!("{base}/forks/{target_fork}/invocations/{session}/streams/requests");
                let uri = if path_selector {
                    target.replace(root, &root.to_uppercase())
                } else {
                    format!("{target}?instance={}", root.to_uppercase())
                };
                let mut invalid_sources = vec![
                    format!("{source}?instance={p}"),
                    format!("{source}#fragment"),
                ];
                if path_selector {
                    let other = if root == p { q } else { p };
                    invalid_sources.push(source.replace(root, other));
                }
                for source in invalid_sources {
                    let response = handler
                        .handle_request(
                            Request::builder()
                                .method(http::Method::PUT)
                                .uri(uri.parse().unwrap())
                                .header("host", "example.com")
                                .header("x-golem-session", "{}")
                                .header("stream-forked-from", source)
                                .finish(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                    assert!(harness.recorded_durable_stream_forks().is_empty());
                }
                let offset = StreamOffset::new(OplogIndex::from_u64(42), 0)
                    .as_bytes()
                    .to_vec();
                harness.script_durable_stream_fork_success(
                    ForkStreamSlotSuccess::default(),
                    vec![ReadStreamSlotSuccess {
                        content_type: "application/octet-stream".into(),
                        next_offset: offset.clone(),
                        head_offset: offset,
                        stream_identity: "selected-fork".into(),
                        writable: true,
                        ..Default::default()
                    }],
                );
                let response = handler
                    .handle_request(
                        Request::builder()
                            .method(http::Method::PUT)
                            .uri(uri.parse().unwrap())
                            .header("host", "example.com")
                            .header("x-golem-session", "{}")
                            .header("stream-forked-from", &source)
                            .finish(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::CREATED);
                let expected_url = if path_selector {
                    target.clone()
                } else {
                    format!("{target}?instance={root}")
                };
                assert_eq!(response.headers()[http::header::LOCATION], expected_url);
                let forks = harness.recorded_durable_stream_forks();
                assert_eq!(forks.len(), 1);
                let root_id = root.parse::<AgentId>().unwrap();
                let source_agent_id = AgentId::try_from(forks[0].source_agent_id.unwrap()).unwrap();
                let target_agent_id = AgentId::try_from(forks[0].target_agent_id.unwrap()).unwrap();
                assert_eq!(
                    source_agent_id,
                    if nested {
                        named_fork(root_id, &source_fork)
                    } else {
                        root_id
                    }
                );
                assert_eq!(target_agent_id, named_fork(root_id, &target_fork));
                assert_eq!(target_agent_id.type_tag(), root_id.type_tag());
                assert_eq!(forks[0].source_path, source);
            }
        }
    }
}

#[test]
async fn durable_stream_fork_validates_public_mime_and_translates_executor_representation() {
    let (handler, harness) = request_handler_and_harness();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let source = format!("/writable/invocations/{session}/streams/requests");
    let request = |fork: &str, content_type: Option<&str>, body: Vec<u8>| {
        let mut builder = Request::builder()
            .method(http::Method::PUT)
            .uri(
                format!(
                    "http://ds.example/writable/forks/{fork}/invocations/{session}/streams/requests"
                )
                .parse()
                .unwrap(),
            )
            .header(http::header::HOST, "ds.example")
            .header("x-golem-session", "{}")
            .header("stream-forked-from", &source)
            .header("stream-fork-sub-offset", "2");
        if let Some(content_type) = content_type {
            builder = builder.content_type(content_type);
        }
        builder.body(body)
    };

    let mismatch_fork =
        golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let response = handler
        .handle_request(request(
            &mismatch_fork,
            Some("application/octet-stream"),
            vec![1],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(harness.recorded_durable_stream_forks().is_empty());

    let explicit_fork =
        golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let response = handler
        .handle_request(request(
            &explicit_fork,
            Some("Application/Vnd.Golem.Fragment; version=1"),
            vec![1],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let forks = harness.recorded_durable_stream_forks();
    assert_eq!(forks.len(), 1);
    assert_eq!(forks[0].slot, "input");
    assert_eq!(forks[0].source_path, source);
    assert_eq!(forks[0].sub_offset, 2);
    assert_eq!(
        forks[0].content_type.as_deref(),
        Some("application/octet-stream")
    );

    let inherited_fork =
        golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let response = handler
        .handle_request(request(&inherited_fork, None, Vec::new()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let forks = harness.recorded_durable_stream_forks();
    assert_eq!(forks.len(), 2);
    assert_eq!(forks[1].content_type, None);
}

#[test]
async fn durable_stream_close_only_fork_ignores_content_type() {
    let (handler, harness) = request_handler_and_harness();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let fork = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let source = format!("/writable/invocations/{session}/streams/requests");
    let request = Request::builder()
        .method(http::Method::PUT)
        .uri(
            format!(
                "http://ds.example/writable/forks/{fork}/invocations/{session}/streams/requests"
            )
            .parse()
            .unwrap(),
        )
        .header(http::header::HOST, "ds.example")
        .header("x-golem-session", "{}")
        .header("stream-forked-from", source)
        .header("stream-closed", "true")
        .content_type("application/not-the-slot-type")
        .finish();

    let response = handler.handle_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let forks = harness.recorded_durable_stream_forks();
    assert_eq!(forks.len(), 1);
    assert!(forks[0].closed);
    assert_eq!(forks[0].content_type, None);
}

#[test]
async fn durable_stream_successful_fork_preserves_partial_utf8_byte_prefix() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ForkStreamSlotSuccess, ReadStreamSlotSuccess, StreamSlotItem, stream_slot_item,
    };
    use golem_common::model::OplogIndex;
    use golem_common::model::durable_stream::StreamOffset;

    let (handler, harness) = request_handler_and_harness();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let fork = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let source = format!("/writable/invocations/{session}/streams/requests");
    let origin = StreamOffset::new(OplogIndex::from_u64(42), 0);
    let metadata = ReadStreamSlotSuccess {
        content_type: "application/octet-stream".into(),
        next_offset: origin.as_bytes().to_vec(),
        head_offset: origin.as_bytes().to_vec(),
        stream_identity: "forked-stream".into(),
        writable: true,
        invocation_key: Some(uuid::Uuid::from_u128(1).into()),
        agent_fingerprint: Some(uuid::Uuid::from_u128(2).into()),
        ..Default::default()
    };
    let page = ReadStreamSlotSuccess {
        items: vec![StreamSlotItem {
            offset: origin.as_bytes().to_vec(),
            content: Some(stream_slot_item::Content::PackedU8(vec![0xe2, 0x82])),
        }],
        up_to_date: true,
        ..metadata.clone()
    };
    harness.script_durable_stream_fork_success(
        ForkStreamSlotSuccess {
            source_path: source.clone(),
            fork_offset: origin.as_bytes().to_vec(),
            sub_offset: 2,
            ..Default::default()
        },
        // The fork, then the GET's resolve and its read, then the DELETE's resolve.
        vec![metadata.clone(), metadata.clone(), page, metadata],
    );

    let fork_path = format!("/writable/forks/{fork}/invocations/{session}/streams/requests");
    let response = handler
        .handle_request(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("http://ds.example{fork_path}").parse().unwrap())
                .header(http::header::HOST, "ds.example")
                .header("x-golem-session", "{}")
                .header("stream-forked-from", &source)
                .header("stream-fork-offset", origin.to_string())
                .header("stream-fork-sub-offset", "2")
                .finish(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response.headers().get(http::header::CONTENT_TYPE),
        Some(&"application/vnd.golem.fragment".parse().unwrap())
    );
    let forks = harness.recorded_durable_stream_forks();
    assert_eq!(forks.len(), 1);
    assert_eq!(forks[0].fork_offset, Some(origin.as_bytes().to_vec()));
    assert_eq!(forks[0].sub_offset, 2);
    assert_eq!(forks[0].slot, "input");
    assert_eq!(forks[0].content_type, None);

    let response = handler
        .handle_request(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("http://ds.example{fork_path}").parse().unwrap())
                .header(http::header::HOST, "ds.example")
                .header("x-golem-session", "{}")
                .finish(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(http::header::CONTENT_TYPE),
        Some(&"application/vnd.golem.fragment".parse().unwrap())
    );
    assert_eq!(
        response.into_body().into_bytes().await.unwrap().as_ref(),
        [0xe2, 0x82]
    );

    let response = handler
        .handle_request(
            Request::builder()
                .method(http::Method::DELETE)
                .uri(format!("http://ds.example{fork_path}").parse().unwrap())
                .header(http::header::HOST, "ds.example")
                .header("x-golem-session", "{}")
                .finish(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let controls = harness.recorded_durable_stream_controls();
    assert_eq!(controls.len(), 1);
    assert_eq!(controls[0].producer_agent_id, forks[0].target_agent_id);
    let control = controls[0].export_control.as_ref().unwrap();
    assert_eq!(control.route_scope, forks[0].route_scope);
    assert_eq!(control.session, session);
    assert_eq!(control.slot.as_deref(), Some("input"));
}

#[test]
async fn immutable_file_corpus_through_request_handler() {
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_schema::http::FileMapping;
    use golem_service_base::custom_api::RouterFileIndexEntry;
    use golem_service_base::replayable_stream::ReplayableStream;
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;

    fn decode(value: &serde_json::Value) -> Vec<u8> {
        value
            .as_str()
            .unwrap()
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    ))
    .unwrap();
    let mut tested = 0;
    for case in corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["suite"] == "files" && case["input"]["mode"] == "immutable")
    {
        let id = case["id"].as_str().unwrap();
        let input = &case["input"];
        let expect = &case["expect"];
        let files = Arc::new(InitialAgentFilesService::new(Arc::new(
            InMemoryBlobStorage::new(),
        )));
        let mut route = test_route(1, "/", None, "router");
        route.cors.allowed_patterns = vec![OriginPattern("https://client.example".into())];
        let RouteBehaviour::Mount(router) = &mut route.behavior else {
            unreachable!()
        };
        router.file_bindings = FileMapping::compile_list([("/*", "/$1")]).unwrap();
        let MountFileSource::Router { agent, file_index } = &mut router.files else {
            unreachable!()
        };
        let mut provisions = vec![];
        if input["body_hex"].is_string() {
            provisions.push((decode(&input["body_hex"]), true));
        } else if let Some(revisions) = input["revisions"].as_object() {
            agent.component_revision =
                ComponentRevision::try_from(input["selected_revision"].as_u64().unwrap()).unwrap();
            for (revision, file) in revisions {
                provisions.push((
                    decode(&file["body_hex"]),
                    revision.parse::<u64>().unwrap()
                        == input["selected_revision"].as_u64().unwrap(),
                ));
            }
        } else if let Some(indexes) = input["indexes"].as_array() {
            for index in indexes {
                provisions.push((
                    decode(&index["body_hex"]),
                    index["owner"] == input["selected_owner"],
                ));
            }
        } else {
            assert_eq!(input["provisioned"]["read_only"], false, "{id}");
            provisions.push((decode(&input["provisioned"]["body_hex"]), false));
        }
        for (bytes, indexed) in provisions {
            let size = bytes.len() as u64;
            let key = files
                .put_if_not_exists(
                    EnvironmentId(uuid::Uuid::nil()),
                    bytes
                        .map_item(|item| item.map_err(anyhow::Error::from))
                        .map_error(anyhow::Error::from),
                )
                .await
                .unwrap();
            if indexed {
                file_index.push(RouterFileIndexEntry {
                    path: input["path"].as_str().unwrap().into(),
                    blob_key: key,
                    size,
                });
            }
        }
        let handler = request_handler_with(test_resolver(vec![route]), files);
        let mut request = Request::builder()
            .uri(input["path"].as_str().unwrap().parse().unwrap())
            .method(input["method"].as_str().unwrap().parse().unwrap())
            .header("host", "example.com")
            .header("origin", "https://client.example");
        for header in input["headers"].as_array().into_iter().flatten() {
            request = request.header(header[0].as_str().unwrap(), header[1].as_str().unwrap());
        }
        let response = handler
            .handle_request(request.finish())
            .await
            .unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let status = expect["status"]
            .as_u64()
            .unwrap_or(if expect["lookup"] == "absent" {
                404
            } else {
                200
            });
        assert_eq!(u64::from(response.status().as_u16()), status, "{id}");
        assert_eq!(
            response.headers()["access-control-allow-origin"],
            "https://client.example",
            "{id}"
        );
        for header in expect["headers"].as_array().into_iter().flatten() {
            assert_eq!(
                response.headers().get(header[0].as_str().unwrap()).unwrap(),
                header[1].as_str().unwrap(),
                "{id}"
            );
        }
        for header in expect["absent_headers"].as_array().into_iter().flatten() {
            assert!(
                !response.headers().contains_key(header.as_str().unwrap()),
                "{id}"
            );
        }
        if !expect["body_hex"].is_null() {
            assert_eq!(
                response.into_body().into_vec().await.unwrap(),
                decode(&expect["body_hex"]),
                "{id}"
            );
        }
        tested += 1;
    }
    assert_eq!(tested, 11);
}

#[test]
#[test_r::timeout("20s")]
async fn immutable_files_over_http1_and_http2_do_not_cache_contents() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use golem_schema::http::FileMapping;
    use golem_service_base::custom_api::RouterFileIndexEntry;
    use golem_service_base::replayable_stream::ReplayableStream;
    use golem_service_base::storage::blob::{
        BlobStorage, BlobStorageNamespace, memory::InMemoryBlobStorage,
    };
    use tokio_util::task::AbortOnDropHandle;

    for http2 in [false, true] {
        let storage = Arc::new(InMemoryBlobStorage::new());
        let files = Arc::new(InitialAgentFilesService::new(storage.clone()));
        let environment_id = EnvironmentId(uuid::Uuid::nil());
        let key = files
            .put_if_not_exists(
                environment_id,
                b"abcdefg"
                    .to_vec()
                    .map_item(|item| item.map_err(anyhow::Error::from))
                    .map_error(anyhow::Error::from),
            )
            .await
            .unwrap();
        let mut route = test_route(1, "/", None, "router");
        route.cors.allowed_patterns = vec![OriginPattern("https://client.example".into())];
        let RouteBehaviour::Mount(router) = &mut route.behavior else {
            unreachable!()
        };
        router.file_bindings = FileMapping::compile_list([("/asset", "/private/a.txt")]).unwrap();
        let MountFileSource::Router { file_index, .. } = &mut router.files else {
            unreachable!()
        };
        file_index.push(RouterFileIndexEntry {
            path: "/private/a.txt".into(),
            blob_key: key,
            size: 7,
        });
        let handler = Arc::new(request_handler_with(test_resolver(vec![route]), files));
        let endpoint = CustomApiPoemEndpoint::new(handler);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = poem::listener::TcpAcceptor::from_tokio(listener).unwrap();
        let _server = AbortOnDropHandle::new(tokio::spawn(golem_service_base::http_server::run(
            acceptor,
            endpoint,
            Default::default(),
        )));
        let builder = reqwest::Client::builder().timeout(Duration::from_secs(5));
        let client = if http2 {
            builder.http2_prior_knowledge()
        } else {
            builder.http1_only()
        }
        .build()
        .unwrap();
        for (method, conditional, status, length, bytes) in [
            (
                reqwest::Method::GET,
                false,
                200,
                Some("7"),
                b"abcdefg".as_slice(),
            ),
            (reqwest::Method::HEAD, false, 200, Some("7"), b"".as_slice()),
            (reqwest::Method::GET, true, 304, None, b"".as_slice()),
            (reqwest::Method::HEAD, true, 304, None, b"".as_slice()),
        ] {
            let mut request = client.request(method, format!("http://{address}/asset"));
            if conditional {
                request = request.header("if-none-match", "*");
            }
            let response = request.send().await.unwrap();
            assert_eq!(
                response.version(),
                if http2 {
                    http::Version::HTTP_2
                } else {
                    http::Version::HTTP_11
                }
            );
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response
                    .headers()
                    .get("content-length")
                    .map(|v| v.to_str().unwrap()),
                length
            );
            assert_eq!(response.bytes().await.unwrap().as_ref(), bytes);
        }
        storage
            .delete(
                "test",
                "delete",
                BlobStorageNamespace::InitialAgentFiles { environment_id },
                &std::path::PathBuf::from(key.0.to_string()),
            )
            .await
            .unwrap();
        for (method, conditional) in [
            (reqwest::Method::GET, false),
            (reqwest::Method::GET, true),
            (reqwest::Method::HEAD, true),
        ] {
            let mut request = client
                .request(method, format!("http://{address}/asset"))
                .header("origin", "https://client.example");
            if conditional {
                request = request.header("if-none-match", "*");
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                response.headers()["access-control-allow-origin"],
                "https://client.example"
            );
            let body = response.text().await.unwrap();
            assert!(
                !body.contains("private") && !body.contains("blob"),
                "{body}"
            );
        }
    }
}

struct MovingOpenApiLookup(std::sync::atomic::AtomicBool);

#[async_trait]
impl HttpApiDefinitionsLookup for MovingOpenApiLookup {
    async fn get(
        &self,
        _: &golem_common::model::domain_registration::Domain,
    ) -> Result<CompiledRoutes, ApiDefinitionLookupError> {
        use crate::custom_api::route_resolver::tests::test_route;
        let moved = self.0.load(std::sync::atomic::Ordering::SeqCst);
        let mut router = test_route(1, "/router", None, "router");
        let RouteBehaviour::Mount(behavior) = &mut router.behavior else {
            unreachable!()
        };
        behavior.openapi_provider = Some(MountTarget::AgentMethod(MountAgentMethod {
            agent: behavior.files.agent().clone(),
            method: golem_service_base::custom_api::RouterMethod {
                method_name: "describe".into(),
                input: CompiledInputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::record(vec![])),
                    input_schema: InputSchema::Parameters(vec![]),
                },
                output: CompiledOutputSchema {
                    graph: SchemaGraph::anonymous(SchemaType::string()),
                    output_schema: OutputSchema::Single(Box::new(SchemaType::string())),
                },
            },
        }));
        Ok(CompiledRoutes {
            account_id: AccountId(uuid::Uuid::nil()),
            account_email: AccountEmail::new("test@golem"),
            environment_id: EnvironmentId(uuid::Uuid::nil()),
            deployment_revision: if moved {
                DeploymentRevision::new(3).unwrap()
            } else {
                DeploymentRevision::INITIAL
            },
            security_schemes: HashMap::new(),
            routes: vec![
                test_route(
                    0,
                    if moved {
                        "/new/openapi.json"
                    } else {
                        "/old/openapi.json"
                    },
                    Some("GET"),
                    "reserved",
                ),
                router,
            ],
        })
    }
}

fn openapi_request(path: &str) -> Request {
    Request::builder()
        .uri(path.parse().unwrap())
        .header("host", "example.com")
        .finish()
}

#[test]
#[test_r::timeout("30s")]
async fn in_flight_openapi_snapshot_can_finish_after_endpoint_moves() {
    use crate::custom_api::openapi::test_support::{controlled, document};
    let lookup = Arc::new(MovingOpenApiLookup(std::sync::atomic::AtomicBool::new(
        false,
    )));
    let resolver = RouteResolver::new(&RouteResolverConfig::default(), lookup.clone());
    let mut handler = request_handler_with(
        resolver,
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
    );
    let (service, mut calls) = controlled();
    handler.openapi_service = Arc::new(service);
    let handler = Arc::new(handler);
    let task = tokio::spawn({
        let handler = handler.clone();
        async move {
            handler
                .handle_request(openapi_request("/old/openapi.json"))
                .await
        }
    });
    let (_, old_reply) = calls.recv().await.unwrap();
    lookup.0.store(true, std::sync::atomic::Ordering::SeqCst);
    handler.route_resolver.clear_all().await;
    old_reply.send(Ok(document())).unwrap();
    assert_eq!(task.await.unwrap().unwrap().status(), StatusCode::OK);

    assert!(matches!(
        handler
            .handle_request(openapi_request("/old/openapi.json"))
            .await
            .unwrap_err()
            .error,
        RequestHandlerError::ResolvingRouteFailed(RouteResolverError::NoMatchingRoute)
    ));
    let current = tokio::spawn({
        let handler = handler.clone();
        async move {
            handler
                .handle_request(openapi_request("/new/openapi.json"))
                .await
        }
    });
    calls.recv().await.unwrap().1.send(Ok(document())).unwrap();
    assert_eq!(current.await.unwrap().unwrap().status(), StatusCode::OK);
    let ordinary = handler
        .handle_request(openapi_request("/router/unmapped"))
        .await
        .unwrap();
    assert_eq!(ordinary.status(), StatusCode::NOT_FOUND);
    assert!(calls.try_recv().is_err());
}

#[test]
async fn new_openapi_snapshot_uses_a_new_generation_without_a_provider_deadline() {
    use crate::custom_api::openapi::test_support::{controlled, document};
    let lookup = Arc::new(MovingOpenApiLookup(std::sync::atomic::AtomicBool::new(
        false,
    )));
    let resolver = RouteResolver::new(&RouteResolverConfig::default(), lookup.clone());
    let mut handler = request_handler_with(
        resolver,
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
    );
    let (service, mut calls) = controlled();
    handler.openapi_service = Arc::new(service);
    let handler = Arc::new(handler);

    let first = tokio::spawn({
        let handler = handler.clone();
        async move {
            handler
                .handle_request(openapi_request("/old/openapi.json"))
                .await
        }
    });
    calls.recv().await.unwrap().1.send(Ok(document())).unwrap();
    assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);

    lookup.0.store(true, std::sync::atomic::Ordering::SeqCst);
    handler.route_resolver.clear_all().await;
    let second = tokio::spawn({
        let handler = handler.clone();
        async move {
            handler
                .handle_request(openapi_request("/new/openapi.json"))
                .await
        }
    });
    let (_, reply) = calls.recv().await.unwrap();
    assert!(!reply.is_closed());
    reply.send(Ok(document())).unwrap();
    assert_eq!(second.await.unwrap().unwrap().status(), StatusCode::OK);
}

#[test]
async fn ordinary_traffic_lazy_openapi_corpus() {
    use crate::custom_api::openapi::test_support::{controlled, provider_routes};
    use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
    use futures::{FutureExt, StreamExt};
    use golem_common::model::filesystem::FileReadHead;
    use golem_schema::http::FileMapping;
    use golem_service_base::custom_api::RouterFileIndexEntry;
    use golem_service_base::model::FileReadResponse;
    use golem_service_base::replayable_stream::ReplayableStream;
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    ))
    .unwrap();
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "cache-ordinary-traffic-lazy")
        .unwrap();
    let files = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let bytes = b"static-body".to_vec();
    let key = files
        .put_if_not_exists(
            EnvironmentId(uuid::Uuid::nil()),
            bytes
                .map_item(|item| item.map_err(anyhow::Error::from))
                .map_error(anyhow::Error::from),
        )
        .await
        .unwrap();
    let mut routes = provider_routes(1);
    let RouteBehaviour::Mount(router) = &mut routes[1].behavior else {
        unreachable!()
    };
    router.file_bindings = FileMapping::compile_list([("/static", "/asset")]).unwrap();
    let MountFileSource::Router { file_index, .. } = &mut router.files else {
        unreachable!()
    };
    file_index.push(RouterFileIndexEntry {
        path: "/asset".into(),
        blob_key: key,
        size: 11,
    });
    let mut live = test_route(2, "/live", None, "filesystem");
    let RouteBehaviour::Mount(filesystem) = &mut live.behavior else {
        unreachable!()
    };
    filesystem.file_bindings = FileMapping::compile_list([("/*", "/$1")]).unwrap();
    routes.push(live);
    let harness = route_harness("agent2", ComponentId(uuid::Uuid::nil()), vec![]);
    let key = golem_common::model::agent::AgentKey::new(
        AgentTypeName("agent2".into()),
        golem_common::schema::TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(vec![])),
            golem_common::schema::SchemaValue::Record { fields: vec![] },
        ),
    )
    .unwrap();
    harness.add_keyed_agent(&key);
    harness.file_reads.responses.lock().unwrap().push_back(
        std::future::ready(Ok(FileReadResponse {
            head: FileReadHead::Absent,
            source: golem_common::model::filesystem::FileReadSource::Live,
            body: futures::stream::empty().boxed(),
        }))
        .boxed(),
    );
    let mut handler =
        request_handler_with_worker(test_resolver(routes), files, harness.worker_service.clone());
    let (service, mut calls) = controlled();
    handler.openapi_service = Arc::new(service);
    for event in case["input"]["events"].as_array().unwrap() {
        let (path, status) = match event.as_str().unwrap() {
            "request-handler" => ("/r1/missing", StatusCode::NOT_FOUND),
            "request-static" => ("/r1/static", StatusCode::OK),
            "request-live-files" => ("/live/file", StatusCode::NOT_FOUND),
            other => panic!("unhandled ordinary event {other}"),
        };
        let response = handler.handle_request(openapi_request(path)).await.unwrap();
        assert_eq!(response.status(), status);
        if status == StatusCode::OK {
            assert_eq!(
                response.into_body().into_vec().await.unwrap(),
                b"static-body"
            );
        }
    }
    let file_reads = harness.file_reads.calls.lock().unwrap();
    assert_eq!(file_reads.len(), 1);
    assert_eq!(file_reads[0].path, "/file");
    let mut observed = 0;
    while calls.try_recv().is_ok() {
        observed += 1;
    }
    assert_eq!(
        serde_json::json!(observed),
        case["expect"]["provider_calls"]
    );
}

/// Records each decision and allows it only when every part asks for a granted verb. It denies
/// as an unknown target, as a card model that denies would. The default grants nothing.
#[derive(Default)]
struct RecordingDenier {
    granted: std::sync::Mutex<Vec<golem_common::model::authority::Verb>>,
    requests: std::sync::Mutex<Vec<golem_common::model::authority::AuthorizationRequest>>,
}

#[async_trait]
impl golem_service_base::model::auth::Authorizer for RecordingDenier {
    async fn decide(
        &self,
        request: &golem_common::model::authority::AuthorizationRequest,
    ) -> golem_common::model::authority::Decision {
        self.requests.lock().unwrap().push(request.clone());
        let granted = self.granted.lock().unwrap();
        let parts = request.operation.parts();
        if parts.iter().all(|part| granted.contains(&part.verb)) {
            return golem_common::model::authority::Decision::Allow(Default::default());
        }
        let kind = request.operation.parts()[0]
            .target
            .kind()
            .designated_kind()
            .unwrap();
        golem_common::model::authority::Decision::Deny(
            golem_common::model::authority::Denial::LooksUnknown { kind },
        )
    }

    async fn filter(
        &self,
        _: &golem_common::model::authority::AuthorizationRequest,
        _: Vec<golem_common::model::authority::Target>,
    ) -> Vec<golem_common::model::authority::Target> {
        Vec::new()
    }

    async fn scope(
        &self,
        _: &golem_common::model::authority::AuthorizationRequest,
    ) -> golem_common::model::authority::Scope {
        golem_common::model::authority::Scope::default()
    }
}

/// A request handler whose route authority denies every decision that the test does not grant,
/// with the audit records of those denials.
fn denying_request_handler() -> (
    RequestHandler,
    InvocationHarness,
    Arc<RecordingDenier>,
    Arc<crate::service::worker::test_audit::TestAuditSink>,
) {
    use crate::service::worker::test_audit::{TestAuditSink, audit_into};
    let denier = Arc::new(RecordingDenier::default());
    let sink = TestAuditSink::keeping();
    let (handler, harness) = request_handler_and_harness_with(Arc::new(
        crate::custom_api::route_authority::RouteAuthority::new(
            denier.clone(),
            audit_into(sink.clone()),
        ),
    ));
    (handler, harness, denier, sink)
}

fn durable_stream_request(method: http::Method, path: &str) -> poem::RequestBuilder {
    Request::builder()
        .method(method)
        .uri(format!("http://ds.example{path}").parse().unwrap())
        .header(http::header::HOST, "ds.example")
        .header("x-golem-session", "{}")
        .header(http::header::ORIGIN, "https://client.example")
}

/// The status, the headers except `date`, and the body of `response`.
async fn answer(response: poem::Response) -> (StatusCode, Vec<(String, String)>, Vec<u8>) {
    let status = response.status();
    let mut headers = response
        .headers()
        .iter()
        .filter(|(name, _)| *name != http::header::DATE)
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
        .collect::<Vec<_>>();
    headers.sort();
    let body = response.into_body().into_bytes().await.unwrap().to_vec();
    (status, headers, body)
}

/// A session that the executor knows, with its invocation and the fingerprint of its agent.
fn resolved_session(
    stream_id: Option<uuid::Uuid>,
) -> golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
    golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
        invocation_key: Some(uuid::Uuid::from_u128(0x1a).into()),
        agent_fingerprint: Some(uuid::Uuid::from_u128(0xf1).into()),
        stream_id: stream_id.map(Into::into),
        content_type: "application/json".into(),
        writable: true,
        ..Default::default()
    }
}

#[test]
async fn fork_headers_are_rejected_outside_fork_put() {
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    for path in [
        format!("/writable/invocations/{session}/streams/requests"),
        format!("/writable/forks/branch/invocations/{session}/streams/requests"),
    ] {
        for method in [
            http::Method::GET,
            http::Method::POST,
            http::Method::DELETE,
            http::Method::PUT,
        ] {
            if method == http::Method::PUT && path.contains("/forks/") {
                continue;
            }
            for header in [
                "stream-forked-from",
                "stream-fork-offset",
                "stream-fork-sub-offset",
            ] {
                let (handler, harness) = request_handler_and_harness();
                let response = handler
                    .handle_request(
                        durable_stream_request(method.clone(), &path)
                            .header(header, "value")
                            .finish(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_REQUEST,
                    "{method} {path} {header}"
                );
                assert!(
                    harness
                        .durable_stream_read_requests
                        .lock()
                        .unwrap()
                        .is_empty()
                );
                assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
                assert!(harness.native_sessions.lock().unwrap().appends.is_empty());
            }
        }
    }
}

#[test]
async fn lazy_creation_and_later_appends_require_their_own_authority() {
    use crate::service::worker::test_audit::{TestAuditSink, audit_into};
    use golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess;
    use golem_common::model::authority::CatalogOperation;
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let path = format!("/writable/invocations/{session}/streams/requests");
    let (unknown_handler, unknown_harness) = request_handler_and_harness();
    unknown_harness.script_durable_stream_reads(vec![None]);
    // An unknown fork cannot be lazily created. Its POST uses the same CORS contract.
    let unknown_path = format!("/writable/forks/missing/invocations/{session}/streams/requests");
    let unknown = answer(
        unknown_handler
            .handle_request(durable_stream_request(http::Method::POST, &unknown_path).finish())
            .await
            .unwrap(),
    )
    .await;
    for method in [http::Method::PUT, http::Method::POST] {
        let expected = if method == http::Method::PUT {
            unknown_harness.script_durable_stream_reads(vec![None]);
            answer(
                unknown_handler
                    .handle_request(durable_stream_request(http::Method::HEAD, &path).finish())
                    .await
                    .unwrap(),
            )
            .await
        } else {
            unknown.clone()
        };
        let (handler, harness, denier, _) = denying_request_handler();
        harness.script_durable_stream_reads(vec![None, None]);
        let response = handler
            .handle_request(
                durable_stream_request(method.clone(), &path)
                    .content_type("application/vnd.golem.fragment")
                    .body(if method == http::Method::POST {
                        "input"
                    } else {
                        ""
                    }),
            )
            .await
            .unwrap();
        assert_eq!(
            answer(response).await,
            expected,
            "{method} denial must look unknown"
        );
        assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
        assert!(harness.native_sessions.lock().unwrap().appends.is_empty());
        assert_eq!(
            denier.requests.lock().unwrap()[0].operation.name(),
            CatalogOperation::InvokeAgent
        );
    }

    let denier = Arc::new(RecordingDenier {
        granted: std::sync::Mutex::new(vec![
            golem_common::model::authority::AgentVerb::Invoke.into(),
        ]),
        ..Default::default()
    });
    let (handler, harness) = request_handler_and_harness_with(Arc::new(
        crate::custom_api::route_authority::RouteAuthority::new(
            denier.clone(),
            audit_into(TestAuditSink::keeping()),
        ),
    ));
    let mut ready = resolved_session(Some(uuid::Uuid::from_u128(17)));
    ready.content_type = "application/vnd.golem.fragment".into();
    ready.element_schema = Some(SchemaGraph::anonymous(SchemaType::u8()).into());
    harness
        .durable_stream_creations
        .lock()
        .unwrap()
        .push_back(CreateStreamSessionSuccess {
            invocation_key: ready.invocation_key,
            session,
            ..Default::default()
        });
    harness.script_durable_stream_reads(vec![None, None, Some(ready.clone())]);
    let creating = handler
        .handle_request(
            durable_stream_request(http::Method::POST, &path)
                .content_type("application/vnd.golem.fragment")
                .body("first"),
        )
        .await
        .unwrap();
    assert_eq!(creating.status(), StatusCode::NO_CONTENT);
    assert_eq!(harness.native_sessions.lock().unwrap().appends.len(), 1);
    assert_eq!(
        denier.requests.lock().unwrap().len(),
        1,
        "starting input needs no send"
    );

    harness.script_durable_stream_reads(vec![Some(ready)]);
    let later = handler
        .handle_request(
            durable_stream_request(http::Method::POST, &path)
                .content_type("application/vnd.golem.fragment")
                .body("later"),
        )
        .await
        .unwrap();
    assert_eq!(answer(later).await, unknown);
    assert_eq!(
        harness.native_sessions.lock().unwrap().appends.len(),
        1,
        "denied input must not append"
    );
    assert_eq!(
        denier.requests.lock().unwrap()[1].operation.name(),
        CatalogOperation::AppendStream
    );
}

#[test]
async fn a_denied_durable_stream_request_answers_as_a_never_created_session() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotReadAdmission;
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let session_path = format!("/stream/invocations/{session}");

    let (handler, harness) = request_handler_and_harness();
    harness.script_durable_stream_reads(vec![None]);
    let unknown = answer(
        handler
            .handle_request(durable_stream_request(http::Method::GET, &session_path).finish())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    assert!(
        unknown
            .1
            .iter()
            .any(|(name, _)| name == "access-control-allow-origin")
    );

    // A creating request names nothing that exists, so it differs from the never-created
    // session's read only in the headers that CORS exposes, which come from the route's method.
    let (handler, harness, _, sink) = denying_request_handler();
    let created = handler
        .handle_request(
            durable_stream_request(http::Method::PUT, &session_path)
                .content_type("application/json")
                .body("{}"),
        )
        .await
        .unwrap();
    let exposed = "access-control-expose-headers";
    let without_exposed =
        |(status, headers, body): (StatusCode, Vec<(String, String)>, Vec<u8>)| {
            let headers = headers
                .into_iter()
                .filter(|(name, _)| name != exposed)
                .collect::<Vec<_>>();
            (status, headers, body)
        };
    let created = answer(created).await;
    assert!(created.1.contains(&(
        exposed.to_string(),
        "Golem-Invocation-Id, Golem-Environment-Id, Allow, Retry-After".to_string()
    )));
    assert_eq!(without_exposed(created), without_exposed(unknown.clone()));
    assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].operation, "invoke-agent");

    // Only the read that changes nothing runs before the decision.
    harness.script_durable_stream_reads(vec![Some(resolved_session(None))]);
    let manifest = handler
        .handle_request(durable_stream_request(http::Method::GET, &session_path).finish())
        .await
        .unwrap();
    assert_eq!(answer(manifest).await, unknown);
    assert!(harness.durable_stream_reads.lock().unwrap().is_empty());
    assert_eq!(
        harness
            .durable_stream_read_requests
            .lock()
            .unwrap()
            .iter()
            .map(|read| read.admission)
            .collect::<Vec<_>>(),
        vec![StreamSlotReadAdmission::Head as i32]
    );
    let records = sink.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].operation, "read-invocation");
}

#[test]
async fn each_durable_stream_request_decides_its_own_operation_and_target() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotReadAdmission;
    use golem_common::model::authority::{
        CatalogOperation, InvocationOwner, InvocationTarget, Resource, StreamTarget, Target,
    };
    use golem_common::model::durable_stream::StreamId;
    use golem_common::model::{AgentFingerprint, InvocationId};

    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let session_path = format!("/stream/invocations/{session}");
    let (handler, harness, denier, _) = denying_request_handler();
    let decided = || {
        let mut requests = denier.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let operation = requests.pop().unwrap().operation;
        assert_eq!(operation.parts().len(), 1);
        let part = operation.parts()[0].clone();
        (operation.name(), part.resource, part.target)
    };
    let create = || async {
        let response = handler
            .handle_request(
                durable_stream_request(http::Method::PUT, &session_path)
                    .content_type("application/json")
                    .body("{}"),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    };

    // A start names the agent, with no fingerprint while the agent does not exist.
    create().await;
    let (name, resource, target) = decided();
    assert_eq!(name, CatalogOperation::InvokeAgent);
    assert_eq!(resource, Resource::Method("stream".to_string()));
    let Target::Agent(agent) = target else {
        panic!("a start decides on the agent")
    };
    assert_eq!(agent.agent_type, AgentTypeName("oracle-agent".to_string()));
    assert_eq!(agent.fingerprint, None);
    let agent_id = agent.agent_id;

    // A start on the base route, which generates its session, decides the same way.
    let response = handler
        .handle_request(
            durable_stream_request(http::Method::PUT, "/stream")
                .content_type("application/json")
                .body("{}"),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let (name, resource, target) = decided();
    assert_eq!(name, CatalogOperation::InvokeAgent);
    assert_eq!(resource, Resource::Method("stream".to_string()));
    assert!(matches!(target, Target::Agent(_)));

    // Once the agent exists, the start names its current fingerprint.
    let key = golem_common::model::agent::AgentKey::new(
        AgentTypeName("oracle-agent".into()),
        golem_common::schema::TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(vec![])),
            golem_common::schema::SchemaValue::Record { fields: vec![] },
        ),
    )
    .unwrap();
    let keyed = harness.add_keyed_agent(&key);
    let mut metadata = harness.metadata.lock().unwrap().remove(&keyed).unwrap();
    metadata.agent_id = agent_id;
    let fingerprint = metadata.fingerprint;
    harness.metadata.lock().unwrap().insert(agent_id, metadata);
    create().await;
    let (_, _, target) = decided();
    let Target::Agent(agent) = target else {
        panic!("a start decides on the agent")
    };
    assert_eq!(agent.fingerprint, Some(fingerprint));

    let invocation = InvocationTarget {
        invocation_id: InvocationId(uuid::Uuid::from_u128(0x1a)),
        owner: InvocationOwner::Agent(golem_common::model::authority::AgentTarget {
            fingerprint: Some(AgentFingerprint(uuid::Uuid::from_u128(0xf1))),
            ..agent
        }),
    };
    let stream_id = uuid::Uuid::from_u128(0x5);
    let read_stream = Target::Stream(StreamTarget {
        stream_id: StreamId(stream_id),
        owner: invocation.clone(),
    });
    let read_invocation = Target::Invocation(invocation);
    let slot_path = format!("{session_path}/streams/requests");
    for (method, path, stream, operation, target) in [
        (
            http::Method::GET,
            &session_path,
            Some(stream_id),
            CatalogOperation::ReadInvocation,
            &read_invocation,
        ),
        (
            http::Method::HEAD,
            &session_path,
            Some(stream_id),
            CatalogOperation::ReadInvocation,
            &read_invocation,
        ),
        (
            http::Method::GET,
            &slot_path,
            Some(stream_id),
            CatalogOperation::ReadStream,
            &read_stream,
        ),
        (
            http::Method::HEAD,
            &slot_path,
            Some(stream_id),
            CatalogOperation::ReadStream,
            &read_stream,
        ),
        (
            http::Method::PUT,
            &slot_path,
            Some(stream_id),
            CatalogOperation::ReadStream,
            &read_stream,
        ),
        // A value slot, or a slot of a session that never started, has no stream.
        (
            http::Method::GET,
            &slot_path,
            None,
            CatalogOperation::ReadInvocation,
            &read_invocation,
        ),
        (
            http::Method::PUT,
            &slot_path,
            None,
            CatalogOperation::ReadInvocation,
            &read_invocation,
        ),
    ] {
        harness.script_durable_stream_reads(vec![Some(resolved_session(stream))]);
        let response = handler
            .handle_request(
                durable_stream_request(method.clone(), path)
                    .content_type("application/json")
                    .finish(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
        assert!(harness.durable_stream_reads.lock().unwrap().is_empty());
        assert_eq!(
            std::mem::take(&mut *harness.durable_stream_read_requests.lock().unwrap())
                .iter()
                .map(|read| read.admission)
                .collect::<Vec<_>>(),
            vec![StreamSlotReadAdmission::Head as i32],
            "{method} {path}"
        );
        assert_eq!(
            decided(),
            (operation, Resource::None, target.clone()),
            "{method} {path} {stream:?}"
        );
    }
    assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
}

#[test]
async fn a_lazy_append_stays_with_the_agent_incarnation_that_allowed_its_start() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess;

    let (handler, harness) = request_handler_and_harness();
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let base = format!("/writable/invocations/{session}");
    let invocation_key = Some(uuid::Uuid::from_u128(0x1a).into());
    harness
        .durable_stream_creations
        .lock()
        .unwrap()
        .push_back(CreateStreamSessionSuccess {
            invocation_key,
            ..Default::default()
        });
    let created = handler
        .handle_request(
            durable_stream_request(http::Method::PUT, &base)
                .content_type("application/json")
                .body("{}"),
        )
        .await
        .unwrap();
    assert!(created.status().is_success(), "{}", created.status());
    let agent_id = *harness.metadata_reads.lock().unwrap().last().unwrap();
    let key = golem_common::model::agent::AgentKey::new(
        AgentTypeName("oracle-agent".into()),
        golem_common::schema::TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(vec![])),
            golem_common::schema::SchemaValue::Record { fields: vec![] },
        ),
    )
    .unwrap();
    let keyed = harness.add_keyed_agent(&key);
    let mut metadata = harness.metadata.lock().unwrap().remove(&keyed).unwrap();
    metadata.agent_id = agent_id;
    let fingerprint = metadata.fingerprint;
    harness.metadata.lock().unwrap().insert(agent_id, metadata);

    for (ready_fingerprint, ready_invocation, expected_status) in [
        (fingerprint.0, invocation_key, StatusCode::NO_CONTENT),
        (
            uuid::Uuid::from_u128(0xf2),
            invocation_key,
            StatusCode::NOT_FOUND,
        ),
        (
            fingerprint.0,
            Some(uuid::Uuid::from_u128(0x1b).into()),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let mut ready = resolved_session(Some(uuid::Uuid::from_u128(17)));
        ready.invocation_key = ready_invocation;
        ready.agent_fingerprint = Some(ready_fingerprint.into());
        ready.content_type = "application/vnd.golem.fragment".into();
        ready.element_schema = Some(SchemaGraph::anonymous(SchemaType::u8()).into());
        harness
            .durable_stream_creations
            .lock()
            .unwrap()
            .push_back(CreateStreamSessionSuccess {
                invocation_key,
                ..Default::default()
            });
        harness.script_durable_stream_reads(vec![None, None, Some(ready)]);
        let response = handler
            .handle_request(
                durable_stream_request(http::Method::POST, &format!("{base}/streams/requests"))
                    .content_type("application/vnd.golem.fragment")
                    .body("input"),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status);
        assert_eq!(harness.native_sessions.lock().unwrap().appends.len(), 1);
    }
}

#[test]
async fn an_allowed_durable_stream_start_names_the_decided_agent_fingerprint() {
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let session_path = format!("/stream/invocations/{session}");
    let (handler, harness) = request_handler_and_harness();
    let start = || async {
        harness.durable_stream_creations.lock().unwrap().push_back(
            golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess {
                invocation_key: Some(uuid::Uuid::from_u128(0x1a).into()),
                ..Default::default()
            },
        );
        let response = handler
            .handle_request(
                durable_stream_request(http::Method::PUT, &session_path)
                    .content_type("application/json")
                    .body("{}"),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        let start = harness
            .native_sessions
            .lock()
            .unwrap()
            .starts
            .pop()
            .unwrap();
        start.expected_callee_fingerprint
    };

    // A start on a missing agent names no incarnation.
    assert_eq!(start().await, None);

    // A start on an existing agent names the incarnation that the decision saw.
    let agent_id = *harness.metadata_reads.lock().unwrap().last().unwrap();
    let key = golem_common::model::agent::AgentKey::new(
        AgentTypeName("oracle-agent".into()),
        golem_common::schema::TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(vec![])),
            golem_common::schema::SchemaValue::Record { fields: vec![] },
        ),
    )
    .unwrap();
    let keyed = harness.add_keyed_agent(&key);
    let mut metadata = harness.metadata.lock().unwrap().remove(&keyed).unwrap();
    metadata.agent_id = agent_id;
    let fingerprint = metadata.fingerprint;
    harness.metadata.lock().unwrap().insert(agent_id, metadata);
    assert_eq!(start().await, Some(fingerprint.0.into()));
}

#[test]
async fn an_allowed_durable_stream_read_touches_only_the_decided_invocation() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotReadAdmission;

    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let session_path = format!("/stream/invocations/{session}");
    let slot_path = format!("{session_path}/streams/responses");
    let (handler, harness) = request_handler_and_harness();
    let decided = resolved_session(Some(uuid::Uuid::from_u128(0x5)));
    for path in [&session_path, &slot_path] {
        let touched = golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
            element_schema: Some(SchemaGraph::anonymous(SchemaType::string()).into()),
            ..decided.clone()
        };
        harness.script_durable_stream_reads(vec![Some(decided.clone()), Some(touched)]);
        let response = handler
            .handle_request(durable_stream_request(http::Method::GET, path).finish())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let reads = std::mem::take(&mut *harness.durable_stream_read_requests.lock().unwrap())
            .into_iter()
            .map(|read| (read.admission, read.invocation_key))
            .collect::<Vec<_>>();
        assert_eq!(
            reads,
            vec![
                (StreamSlotReadAdmission::Head as i32, None),
                (
                    StreamSlotReadAdmission::TouchingOriginGet as i32,
                    decided.invocation_key
                ),
            ],
            "{path}"
        );
    }
}

/// The read after the last item of an invocation that an `sse` route started.
fn sse_batch() -> golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        StreamSlotInvocationOutcome, stream_slot_invocation_outcome::Outcome,
    };
    golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
        closed: true,
        up_to_date: true,
        next_offset: vec![9; 24],
        element_schema: Some(SchemaGraph::anonymous(SchemaType::string()).into()),
        terminal: Some(
            golem_common::model::durable_stream::StreamTerminal::Finished
                .try_into()
                .unwrap(),
        ),
        outcome: Some(StreamSlotInvocationOutcome {
            outcome: Some(Outcome::Completed(Default::default())),
        }),
        ..resolved_session(Some(uuid::Uuid::from_u128(0x5)))
    }
}

/// Starts an invocation on the `sse` route at `url` and returns the IDs of its start event, its one
/// item and its end event.
async fn sse_event_ids(
    handler: &RequestHandler,
    harness: &InvocationHarness,
    url: &str,
) -> [String; 3] {
    let (ids, body) = sse_start_ending_with(handler, harness, url, sse_batch()).await;
    assert!(body.contains("event: end\n"), "{body}");
    ids
}

/// Like [`sse_event_ids`], with `last` as the read after the item. Also returns the body.
async fn sse_start_ending_with(
    handler: &RequestHandler,
    harness: &InvocationHarness,
    url: &str,
    last: golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess,
) -> ([String; 3], String) {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{StreamSlotItem, stream_slot_item};
    use prost::Message;
    harness.durable_stream_creations.lock().unwrap().push_back(
        golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess {
            invocation_key: Some(uuid::Uuid::from_u128(0x1a).into()),
            ..Default::default()
        },
    );
    let item = golem_common::schema::schema_value_to_proto_with_streams(
        golem_common::schema::SchemaValue::String("item".into()),
        |stream| stream.take_host_endpoint::<u64>(),
    )
    .unwrap();
    let items = golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
        items: vec![StreamSlotItem {
            offset: vec![8; 24],
            content: Some(stream_slot_item::Content::Value(item.encode_to_vec())),
        }],
        next_offset: vec![8; 24],
        terminal: None,
        outcome: None,
        ..sse_batch()
    };
    harness.script_durable_stream_reads(vec![Some(items), Some(last)]);
    let response = handler
        .handle_request(durable_stream_request(http::Method::GET, url).finish())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("golem-invocation-id"));
    let (_, headers, body) = answer(response).await;
    assert!(headers.contains(&(
        "access-control-expose-headers".into(),
        "Golem-Invocation-Id, Golem-Environment-Id, Retry-After".into()
    )));
    assert!(headers.contains(&("content-type".into(), "text/event-stream".into())));
    let body = String::from_utf8(body).unwrap();
    let ids = body
        .lines()
        .filter_map(|line| line.strip_prefix("id: "))
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert!(body.starts_with(&format!("id: {}\n\n", ids[0])), "{body}");
    harness.durable_stream_read_requests.lock().unwrap().clear();
    harness.native_sessions.lock().unwrap().starts.clear();
    (ids.try_into().unwrap(), body)
}

fn sse_resume(path: &str, event_id: &str) -> Request {
    durable_stream_request(http::Method::GET, path)
        .header("last-event-id", event_id)
        .finish()
}

#[test]
async fn a_denied_sse_request_answers_as_an_unknown_invocation() {
    use golem_common::model::authority::CatalogOperation;

    let (starter, harness) = request_handler_and_harness();
    let [start_id, _, end_id] = sse_event_ids(&starter, &harness, "/events").await;

    // The executor does not know the invocation of a valid ID.
    harness.script_durable_stream_reads(vec![None]);
    let unknown = answer(
        starter
            .handle_request(sse_resume("/events", &start_id))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    assert!(unknown.2.is_empty());

    // A denied start starts nothing.
    let (denied, denied_harness, denier, sink) = denying_request_handler();
    let started = denied
        .handle_request(durable_stream_request(http::Method::GET, "/events").finish())
        .await
        .unwrap();
    assert_eq!(answer(started).await, unknown);
    assert!(
        denied_harness
            .native_sessions
            .lock()
            .unwrap()
            .starts
            .is_empty()
    );

    // A caller without the read grant cannot tell a real ID from an unknown one, also after the
    // stream ended.
    for id in [&start_id, &end_id] {
        denied_harness.script_durable_stream_reads(vec![Some(resolved_session(Some(
            uuid::Uuid::from_u128(0x5),
        )))]);
        let resumed = denied
            .handle_request(sse_resume("/events", id))
            .await
            .unwrap();
        assert_eq!(answer(resumed).await, unknown);
    }
    assert_eq!(
        denier
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.operation.name())
            .collect::<Vec<_>>(),
        [
            CatalogOperation::InvokeAgent,
            CatalogOperation::ReadInvocation,
            CatalogOperation::ReadInvocation
        ]
    );
    assert_eq!(sink.records().len(), 3);

    // The caller that started the invocation resumes it, and is told when it ended.
    harness.script_durable_stream_reads(vec![Some(sse_batch()), Some(sse_batch())]);
    let resumed = starter
        .handle_request(sse_resume("/events", &start_id))
        .await
        .unwrap();
    assert_eq!(resumed.status(), StatusCode::OK);
    assert!(resumed.headers().contains_key("golem-invocation-id"));
    let (_, _, body) = answer(resumed).await;
    assert!(String::from_utf8(body).unwrap().contains("event: end\n"));
    harness.script_durable_stream_reads(vec![Some(sse_batch())]);
    let ended = starter
        .handle_request(sse_resume("/events", &end_id))
        .await
        .unwrap();
    assert_eq!(ended.status(), StatusCode::NO_CONTENT);
    assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
}

/// A deployment whose `sse` routes take the argument `count` as `parameter`, on their path followed
/// by `suffix`.
fn deployed_sse_routes(
    suffix: Option<PathSegment>,
    parameter: golem_service_base::custom_api::MethodParameter,
) -> (RequestHandler, InvocationHarness) {
    let mut routes = durable_stream_routes().routes;
    for route in &mut routes {
        if let RouteBehaviour::CallAgent(call) = &mut route.behavior
            && call.route_mode == AgentRouteMode::Sse
        {
            route.path.extend(suffix.clone());
            call.method_input = compiled_input(InputSchema::parameters([
                golem_common::schema::NamedField::user_supplied("count", SchemaType::u32()),
            ]));
            call.method_parameters = vec![parameter.clone()];
        }
    }
    request_handler_of_routes(routes)
}

fn request_handler_of_routes(
    routes: Vec<golem_service_base::custom_api::CompiledRoute>,
) -> (RequestHandler, InvocationHarness) {
    let harness = invocation_harness();
    let handler = request_handler_with_worker(
        crate::custom_api::route_resolver::tests::test_resolver(routes),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
    );
    (handler, harness)
}

/// Starts a stream at `url` on `first`, and resumes it at the same URL on `second`.
async fn assert_sse_resumes_after_redeploy(
    url: &str,
    first: (RequestHandler, InvocationHarness),
    second: &(RequestHandler, InvocationHarness),
) {
    let [start_id, ..] = sse_event_ids(&first.0, &first.1, url).await;
    let (handler, harness) = second;
    harness.script_durable_stream_reads(vec![Some(sse_batch()), Some(sse_batch())]);
    let resumed = handler
        .handle_request(sse_resume(url, &start_id))
        .await
        .unwrap();
    assert_eq!(resumed.status(), StatusCode::OK);
    let (_, _, body) = answer(resumed).await;
    assert!(String::from_utf8(body).unwrap().contains("event: end\n"));
    assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
}

#[test]
async fn an_sse_resume_ignores_a_renamed_query_binding() {
    use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
    use golem_service_base::custom_api::{MethodParameter, PathSegmentType, QueryOrHeaderType};
    let deployed = |name: &str| {
        deployed_sse_routes(
            None,
            MethodParameter::Query {
                query_parameter_name: name.into(),
                parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::U32),
            },
        )
    };
    let url = "/events?count=3";
    let second = deployed("limit");
    assert_sse_resumes_after_redeploy(url, deployed("count"), &second).await;

    // The same URL without an event ID is a start, which reads the arguments.
    let (handler, harness) = second;
    let started = CustomApiPoemEndpoint::new(Arc::new(handler))
        .execute(durable_stream_request(http::Method::GET, url).finish())
        .await;
    assert_eq!(started.status(), StatusCode::BAD_REQUEST);
    assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
}

#[test]
async fn an_sse_resume_ignores_a_renamed_path_variable() {
    use golem_service_base::custom_api::{MethodParameter, PathSegmentType};
    let deployed = |name: &str| {
        deployed_sse_routes(
            Some(PathSegment::Variable {
                display_name: name.into(),
            }),
            MethodParameter::Path {
                path_segment_index: 0.into(),
                parameter_type: PathSegmentType::U32,
            },
        )
    };
    assert_sse_resumes_after_redeploy("/events/3", deployed("count"), &deployed("limit")).await;
}

#[test]
async fn an_sse_event_id_resumes_only_its_own_invocation() {
    let (handler, harness) = request_handler_and_harness();
    let [start_id, ..] = sse_event_ids(&handler, &harness, "/events").await;
    harness.script_durable_stream_reads(vec![None]);
    let unknown = answer(
        handler
            .handle_request(sse_resume("/events", &start_id))
            .await
            .unwrap(),
    )
    .await;

    // The session belongs to another invocation than the ID names.
    let mut other = resolved_session(Some(uuid::Uuid::from_u128(0x5)));
    other.invocation_key = Some(uuid::Uuid::from_u128(0x1b).into());
    harness.script_durable_stream_reads(vec![Some(other)]);
    let answered = handler
        .handle_request(sse_resume("/events", &start_id))
        .await
        .unwrap();
    assert_eq!(answer(answered).await, unknown);

    // These IDs do not reach the executor.
    harness.durable_stream_read_requests.lock().unwrap().clear();
    let mut altered = start_id.clone();
    let changed = if altered.pop() == Some('A') { 'E' } else { 'A' };
    altered.push(changed);
    for (path, id) in [
        ("/events", altered.as_str()),
        ("/events", ""),
        ("/events", "0000000000000001_0000000000000000"),
        ("/other-events", start_id.as_str()),
    ] {
        let answered = handler.handle_request(sse_resume(path, id)).await.unwrap();
        assert_eq!(answer(answered).await, unknown, "{path} {id}");
    }
    let repeated = durable_stream_request(http::Method::GET, "/events")
        .header("last-event-id", &start_id)
        .header("last-event-id", &start_id)
        .finish();
    assert_eq!(
        answer(handler.handle_request(repeated).await.unwrap()).await,
        unknown
    );
    assert!(
        harness
            .durable_stream_read_requests
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
}

#[test]
async fn an_sse_stream_resumes_on_a_route_with_any_path() {
    // The encoded text of the second path is longer than an event ID may be.
    for literal in [None, Some("é".repeat(1100))] {
        let mut routes = durable_stream_routes().routes;
        let route = routes
            .iter_mut()
            .find(|route| route.route_id == 40)
            .unwrap();
        route.path = literal
            .iter()
            .map(|value| PathSegment::Literal {
                value: value.clone(),
            })
            .collect();
        let url = format!(
            "/{}",
            urlencoding::encode(literal.as_deref().unwrap_or_default())
        );
        let (handler, harness) = request_handler_of_routes(routes);
        let ids = sse_event_ids(&handler, &harness, &url).await;
        for id in &ids[..2] {
            harness.script_durable_stream_reads(vec![Some(sse_batch()), Some(sse_batch())]);
            let resumed = handler.handle_request(sse_resume(&url, id)).await.unwrap();
            assert_eq!(resumed.status(), StatusCode::OK, "{url}");
            let (_, _, body) = answer(resumed).await;
            assert!(String::from_utf8(body).unwrap().contains(&ids[2]), "{url}");
        }
        harness.script_durable_stream_reads(vec![Some(sse_batch())]);
        let ended = handler
            .handle_request(sse_resume(&url, &ids[2]))
            .await
            .unwrap();
        assert_eq!(ended.status(), StatusCode::NO_CONTENT, "{url}");
        assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
    }
}

#[test]
async fn an_sse_stream_ends_when_its_failure_exceeds_the_public_json_limit() {
    use golem_common::model::durable_stream::{StreamError, StreamTerminal};
    use golem_common::model::invocation_session_public::MAX_COLLECTION_SIZE;
    use golem_common::schema::{BinaryValuePayload, SchemaValue, TypedSchemaValue};
    for (size, kind) in [
        (MAX_COLLECTION_SIZE, "failed"),
        (MAX_COLLECTION_SIZE + 1, "resource-exhausted"),
    ] {
        let declared = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::binary(Default::default())),
            SchemaValue::Binary(BinaryValuePayload {
                bytes: vec![7; size],
                mime_type: None,
            }),
        );
        let failed = golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
            terminal: Some(
                StreamTerminal::Failed(StreamError::Failed(Box::new(declared)))
                    .try_into()
                    .unwrap(),
            ),
            ..sse_batch()
        };
        let (handler, harness) = request_handler_and_harness();
        let ([.., last_id], body) =
            sse_start_ending_with(&handler, &harness, "/events", failed.clone()).await;
        let (_, failure) = body.split_once("event: failure\n").unwrap();
        let data = failure
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        let data: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(data["kind"], kind, "{size}");

        harness.script_durable_stream_reads(vec![Some(failed)]);
        let ended = handler
            .handle_request(sse_resume("/events", &last_id))
            .await
            .unwrap();
        assert_eq!(ended.status(), StatusCode::NO_CONTENT, "{size}");
    }
}

/// A request on the writable route family that creates a session.
struct CreatingRequest {
    method: http::Method,
    path: String,
    content_type: &'static str,
    body: &'static [u8],
    /// What the executor's reads answer when the session does not exist until the request
    /// creates it.
    reads: Vec<Option<golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess>>,
}

fn creating_requests(session: &str) -> Vec<CreatingRequest> {
    let base = "/writable".to_string();
    let session_path = format!("{base}/invocations/{session}");
    let slot_path = format!("{session_path}/streams/requests");
    let slot_type = "application/vnd.golem.fragment";
    let offset = golem_common::model::durable_stream::StreamOffset::new(
        golem_common::model::OplogIndex::from_u64(42),
        0,
    )
    .as_bytes()
    .to_vec();
    let ready = golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
        element_schema: Some(SchemaGraph::anonymous(SchemaType::u8()).into()),
        content_type: "application/octet-stream".into(),
        next_offset: offset.clone(),
        head_offset: offset,
        ..resolved_session(None)
    };
    vec![
        CreatingRequest {
            method: http::Method::PUT,
            path: base,
            content_type: "application/json",
            body: b"{}",
            reads: vec![],
        },
        CreatingRequest {
            method: http::Method::PUT,
            path: session_path,
            content_type: "application/json",
            body: b"{}",
            reads: vec![],
        },
        CreatingRequest {
            method: http::Method::PUT,
            path: slot_path.clone(),
            content_type: slot_type,
            body: b"",
            reads: vec![None, None, Some(ready.clone())],
        },
        CreatingRequest {
            method: http::Method::POST,
            path: slot_path,
            content_type: slot_type,
            body: b"\x07",
            reads: vec![None, None, Some(ready)],
        },
    ]
}

const EXPIRY_HEADERS: [(&str, &str); 2] = [
    ("stream-ttl", "60"),
    ("stream-expires-at", "2099-01-01T00:00:00Z"),
];

#[test]
async fn each_creating_request_accepts_an_expiry_policy() {
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    for (name, value) in EXPIRY_HEADERS {
        for CreatingRequest {
            method,
            path,
            content_type,
            body,
            reads,
        } in creating_requests(&session)
        {
            let (handler, harness) = request_handler_and_harness();
            harness.script_durable_stream_reads(reads);
            harness.durable_stream_creations.lock().unwrap().push_back(
                golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess {
                    invocation_key: Some(uuid::Uuid::from_u128(0x1a).into()),
                    ..Default::default()
                },
            );
            let response = handler
                .handle_request(
                    durable_stream_request(method.clone(), &path)
                        .content_type(content_type)
                        .header(name, value)
                        .body(body),
                )
                .await
                .unwrap();
            assert!(
                response.status().is_success(),
                "{method} {path} with {name}: {}",
                response.status()
            );
            assert_eq!(harness.native_sessions.lock().unwrap().starts.len(), 1);
        }
    }
}

#[test]
async fn an_append_to_an_existing_session_refuses_an_expiry_policy() {
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let path = format!("/writable/invocations/{session}/streams/requests");
    for (name, value) in EXPIRY_HEADERS {
        let (handler, harness) = request_handler_and_harness();
        harness.script_durable_stream_reads(vec![Some(resolved_session(None))]);
        let response = handler
            .handle_request(
                durable_stream_request(http::Method::POST, &path)
                    .content_type("application/vnd.golem.fragment")
                    .header(name, value)
                    .body(vec![7u8]),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
        let sessions = harness.native_sessions.lock().unwrap();
        assert!(sessions.appends.is_empty());
        assert!(sessions.starts.is_empty());
    }
}

/// Another request creates the session between the reads of an append and its creation, so the
/// append with an expiry header is refused as one to an existing session.
#[test]
async fn an_append_that_loses_the_creation_race_refuses_an_expiry_policy() {
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let append = creating_requests(&session).pop().unwrap();
    assert_eq!(append.method, http::Method::POST);
    for (expiry, status, appends) in [
        (true, StatusCode::BAD_REQUEST, 0),
        (false, StatusCode::NO_CONTENT, 1),
    ] {
        let (handler, harness) = request_handler_and_harness();
        let mut reads = append.reads.clone();
        reads.insert(reads.len() - 1, Some(resolved_session(None)));
        harness.script_durable_stream_reads(reads);
        harness.durable_stream_creations.lock().unwrap().push_back(
            golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess {
                invocation_key: Some(uuid::Uuid::from_u128(0x1a).into()),
                replayed: true,
                ..Default::default()
            },
        );
        let mut request = durable_stream_request(append.method.clone(), &append.path)
            .content_type(append.content_type);
        if expiry {
            request = request.header("stream-ttl", "60");
        }
        let response = handler
            .handle_request(request.body(append.body))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers().contains_key("golem-invocation-id"),
            !expiry
        );
        assert_eq!(
            harness.native_sessions.lock().unwrap().appends.len(),
            appends
        );
    }
}

#[test]
async fn an_append_that_finds_a_competing_session_requires_send_before_its_response() {
    use crate::service::worker::test_audit::{TestAuditSink, audit_into};
    use golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess;
    use golem_common::model::authority::{AgentVerb, CatalogOperation, InvocationVerb};

    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let path = format!("/writable/invocations/{session}/streams/requests");
    for found_before_create in [true, false] {
        for expiry in [true, false] {
            let denier = Arc::new(RecordingDenier {
                granted: std::sync::Mutex::new(vec![
                    AgentVerb::Invoke.into(),
                    InvocationVerb::Cancel.into(),
                ]),
                ..Default::default()
            });
            let (handler, harness) = request_handler_and_harness_with(Arc::new(
                crate::custom_api::route_authority::RouteAuthority::new(
                    denier.clone(),
                    audit_into(TestAuditSink::keeping()),
                ),
            ));
            let mut reads = vec![None];
            if !found_before_create {
                reads.push(None);
                harness.durable_stream_creations.lock().unwrap().push_back(
                    CreateStreamSessionSuccess {
                        invocation_key: resolved_session(None).invocation_key,
                        replayed: true,
                        ..Default::default()
                    },
                );
            }
            reads.push(Some(resolved_session(None)));
            harness.script_durable_stream_reads(reads);
            let mut request = durable_stream_request(http::Method::POST, &path)
                .content_type("application/vnd.golem.fragment");
            if expiry {
                request = request.header("stream-ttl", "60");
            }

            let response = handler.handle_request(request.body("input")).await.unwrap();

            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(!response.headers().contains_key("golem-invocation-id"));
            assert!(harness.native_sessions.lock().unwrap().appends.is_empty());
            assert_eq!(
                denier
                    .requests
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .operation
                    .name(),
                CatalogOperation::SendInvocationInput,
            );
        }
    }
}

/// Another request creates the session between the two reads of an append, so the append goes to
/// an existing session: it creates nothing, and an expiry header is refused.
#[test]
async fn an_append_that_finds_a_new_session_goes_to_it() {
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let append = creating_requests(&session).pop().unwrap();
    assert_eq!(append.method, http::Method::POST);
    let ready = append.reads.last().unwrap().clone();
    for (expiry, status, appends) in [
        (true, StatusCode::BAD_REQUEST, 0),
        (false, StatusCode::NO_CONTENT, 1),
    ] {
        let (handler, harness) = request_handler_and_harness();
        harness.script_durable_stream_reads(vec![
            None,
            Some(resolved_session(None)),
            ready.clone(),
        ]);
        let mut request = durable_stream_request(append.method.clone(), &append.path)
            .content_type(append.content_type);
        if expiry {
            request = request.header("stream-ttl", "60");
        }
        let response = handler
            .handle_request(request.body(append.body))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        let sessions = harness.native_sessions.lock().unwrap();
        assert_eq!(sessions.appends.len(), appends);
        assert!(sessions.starts.is_empty());
    }
}

/// A session keeps the element schema of the component revision that runs it, which can differ
/// from the deployed route's. An append to a session is checked against the session's schema,
/// whichever read finds the session. Only an append that would create the session is checked
/// against the route's schema.
#[test]
async fn an_append_to_a_session_is_checked_against_the_schema_of_the_session() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ReadStreamSlotSuccess, TypedStreamSlotItems, append_to_stream_slot_request::Payload,
    };
    use prost::Message;

    const ABOVE_U16: u32 = 65_536;
    let ready = ReadStreamSlotSuccess {
        element_schema: Some(SchemaGraph::anonymous(SchemaType::u32()).into()),
        ..resolved_session(None)
    };
    let appended = Payload::Values(TypedStreamSlotItems {
        values: vec![
            golem_schema::proto::golem::schema::SchemaValue::try_from(
                golem_common::schema::SchemaValue::U32(ABOVE_U16),
            )
            .unwrap()
            .encode_to_vec(),
        ],
    });
    for (found_by, reads, status, appends) in [
        (
            "the slot read",
            vec![Some(ready.clone())],
            StatusCode::NO_CONTENT,
            vec![Some(appended.clone())],
        ),
        (
            "the session read",
            vec![None, Some(resolved_session(None)), Some(ready)],
            StatusCode::NO_CONTENT,
            vec![Some(appended)],
        ),
        ("no read", vec![None, None], StatusCode::BAD_REQUEST, vec![]),
    ] {
        let (handler, harness) = json_input_handler_and_harness(SchemaType::u16());
        harness.script_durable_stream_reads(reads);
        let session =
            golem_common::model::invocation_session_public::new_durable_stream_session_id();
        let response = handler
            .handle_request(
                durable_stream_request(
                    http::Method::POST,
                    &format!("/writable/invocations/{session}/streams/requests"),
                )
                .content_type("application/json")
                .body(ABOVE_U16.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{found_by}");
        let sessions = harness.native_sessions.lock().unwrap();
        assert!(sessions.starts.is_empty(), "{found_by}");
        assert_eq!(
            sessions
                .appends
                .iter()
                .map(|append| append.payload.clone())
                .collect::<Vec<_>>(),
            appends,
            "{found_by}"
        );
    }
}

/// An output takes no append, so a request on one never creates its session.
#[test]
async fn an_append_to_an_output_of_an_unknown_session_is_not_found() {
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let (handler, harness) = request_handler_and_harness();
    harness.script_durable_stream_reads(vec![None]);
    let response = handler
        .handle_request(
            durable_stream_request(
                http::Method::POST,
                &format!("/writable/invocations/{session}/streams/responses"),
            )
            .content_type("application/json")
            .body("7"),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
}

#[test]
async fn an_expiry_policy_needs_cancel_on_each_creating_request() {
    use golem_common::model::authority::{
        AgentVerb, CatalogOperation, InvocationVerb, Resource, Target, Verb,
    };
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    for CreatingRequest {
        method,
        path,
        content_type,
        body,
        reads,
    } in creating_requests(&session)
    {
        let request = |expiry: bool| {
            let request = durable_stream_request(method.clone(), &path).content_type(content_type);
            if expiry {
                request.header("stream-ttl", "60").body(body)
            } else {
                request.body(body)
            }
        };
        let (handler, harness, denier, _) = denying_request_handler();
        let created =
            golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionSuccess {
                invocation_key: Some(uuid::Uuid::from_u128(0x1a).into()),
                ..Default::default()
            };

        // The answer of a caller who may do nothing is the reference for "looks unknown".
        harness.script_durable_stream_reads(reads.iter().take(2).cloned().collect());
        let denied = answer(handler.handle_request(request(false)).await.unwrap()).await;
        assert_eq!(denied.0, StatusCode::NOT_FOUND, "{method} {path}");
        assert!(denied.2.is_empty(), "{method} {path}");
        assert_eq!(
            denier
                .requests
                .lock()
                .unwrap()
                .pop()
                .unwrap()
                .operation
                .name(),
            CatalogOperation::InvokeAgent
        );

        // Start authority alone does not set a policy, and nothing is created.
        *denier.granted.lock().unwrap() = vec![Verb::Agent(AgentVerb::Invoke)];
        harness.script_durable_stream_reads(reads.iter().take(2).cloned().collect());
        let without_cancel = answer(handler.handle_request(request(true)).await.unwrap()).await;
        assert_eq!(without_cancel, denied, "{method} {path}");
        assert!(harness.native_sessions.lock().unwrap().starts.is_empty());
        let operation = denier.requests.lock().unwrap().pop().unwrap().operation;
        assert_eq!(operation.name(), CatalogOperation::CreateExpiringSession);
        assert_eq!(
            operation.parts()[0].resource,
            Resource::Method("stream".to_string())
        );
        assert!(matches!(operation.parts()[1].target, Target::Agent(_)));

        // The same request without the header succeeds, and so does the policy with `cancel`.
        for (expiry, granted) in [
            (false, vec![Verb::Agent(AgentVerb::Invoke)]),
            (
                true,
                vec![
                    Verb::Agent(AgentVerb::Invoke),
                    Verb::Invocation(InvocationVerb::Cancel),
                ],
            ),
        ] {
            *denier.granted.lock().unwrap() = granted;
            harness.script_durable_stream_reads(reads.clone());
            harness
                .durable_stream_creations
                .lock()
                .unwrap()
                .push_back(created.clone());
            let response = handler.handle_request(request(expiry)).await.unwrap();
            assert!(
                response.status().is_success(),
                "{method} {path} {expiry}: {}",
                response.status()
            );
            assert_eq!(
                std::mem::take(&mut harness.native_sessions.lock().unwrap().starts).len(),
                1
            );
        }
    }
}

#[test]
async fn a_slot_delete_needs_send_on_an_input_and_cancel_on_an_output() {
    use golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotReadAdmission;
    use golem_common::model::authority::{InvocationVerb, Target, Verb};
    let session = golem_common::model::invocation_session_public::new_durable_stream_session_id();
    let read = Verb::Invocation(InvocationVerb::Read);
    let send = Verb::Invocation(InvocationVerb::Send);
    let cancel = Verb::Invocation(InvocationVerb::Cancel);
    // The direction in the invocation's pinned schema decides, also where the route declares the
    // other one.
    for (slot, writable, needed, not_enough) in [
        ("requests", true, send, vec![read, cancel]),
        ("responses", false, cancel, vec![read, send]),
        ("requests", false, cancel, vec![read, send]),
        ("responses", true, send, vec![read, cancel]),
    ] {
        let resolved = golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
            writable,
            ..resolved_session(None)
        };
        let path = format!("/writable/invocations/{session}/streams/{slot}");
        let delete = || durable_stream_request(http::Method::DELETE, &path).finish();
        let (handler, harness, denier, _) = denying_request_handler();
        harness.script_durable_stream_reads(vec![None]);
        let unknown = answer(handler.handle_request(delete()).await.unwrap()).await;
        assert_eq!(unknown.0, StatusCode::NOT_FOUND);

        // A queued session does not know its slots, so there is nothing to decide on.
        harness.script_durable_stream_reads(vec![Some(
            golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess {
                queued: true,
                writable: false,
                ..resolved.clone()
            },
        )]);
        let queued = answer(handler.handle_request(delete()).await.unwrap()).await;
        assert_eq!(queued, unknown, "{slot}");
        assert!(harness.recorded_durable_stream_controls().is_empty());
        assert!(denier.requests.lock().unwrap().is_empty());

        *denier.granted.lock().unwrap() = not_enough;
        harness.script_durable_stream_reads(vec![Some(resolved.clone())]);
        let denied = answer(handler.handle_request(delete()).await.unwrap()).await;
        assert_eq!(denied, unknown, "{slot}");
        assert!(harness.recorded_durable_stream_controls().is_empty());
        let operation = denier.requests.lock().unwrap().pop().unwrap().operation;
        assert_eq!(operation.parts().len(), 1);
        assert_eq!(operation.parts()[0].verb, needed);
        let Target::Invocation(invocation) = &operation.parts()[0].target else {
            panic!("a slot delete decides on the invocation")
        };
        assert_eq!(invocation.invocation_id.0, uuid::Uuid::from_u128(0x1a));

        *denier.granted.lock().unwrap() = vec![needed];
        harness.script_durable_stream_reads(vec![Some(resolved)]);
        let response = handler.handle_request(delete()).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{slot}");
        let controls = harness.recorded_durable_stream_controls();
        assert_eq!(controls.len(), 1);
        assert_eq!(
            controls[0].export_control.as_ref().unwrap().slot_writable,
            Some(writable)
        );
        // Only reads that change nothing run before the decision.
        assert!(
            harness
                .durable_stream_read_requests
                .lock()
                .unwrap()
                .iter()
                .all(|read| read.admission == StreamSlotReadAdmission::Head as i32)
        );
    }
}
