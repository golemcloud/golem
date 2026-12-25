//! The handshake of `webSocket` routes, with a real client.

use super::*;
use crate::custom_api::poem_endpoint::CustomApiPoemEndpoint;
use crate::custom_api::route_authority::{RouteAuthority, test_route_authority};
use crate::custom_api::route_resolver::tests::{test_resolver, test_route};
use crate::service::worker::test_audit::{TestAuditSink, audit_into};
use crate::transport_test_support::server;
use golem_api_grpc::proto::golem::worker::{
    InvocationAccepted, InvocationRejected, InvocationRejectionReason, InvocationResponse,
    invocation_response,
};
use golem_common::model::AgentId;
use golem_common::model::agent::AgentKey;
use golem_common::schema::{AgentMethodSchema, NamedField, SchemaValue, TypedSchemaValue};
use golem_schema::proto::golem::schema::schema_value::Value;
use golem_service_base::custom_api::{
    AgentSelection, MethodParameter, PathSegmentType, QueryOrHeaderType,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::net::SocketAddr;
use test_r::{test, timeout};
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::task::AbortOnDropHandle;

const ENVIRONMENT: EnvironmentId = EnvironmentId(uuid::Uuid::from_u128(0xe1));
const INVOCATION: uuid::Uuid = uuid::Uuid::from_u128(0x1a);

struct Chat {
    harness: InvocationHarness,
    agent: uuid::Uuid,
    address: SocketAddr,
    _server: AbortOnDropHandle<std::io::Result<()>>,
}

/// Serves `GET /chat/{agent}?room=…` of the method `chat(messages: stream<string>, room: string)
/// -> stream<string>` on an existing agent.
async fn chat(authority: Arc<RouteAuthority>) -> Chat {
    let harness = route_harness(
        "oracle-agent",
        DURABLE_STREAM_COMPONENT,
        vec![AgentMethodSchema {
            name: "chat".into(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        }],
    );
    let mut route = test_route(1, "/chat/{agent}", Some("GET"), "typed");
    route.cors.allowed_patterns = vec![OriginPattern("https://client.example".into())];
    let RouteBehaviour::CallAgent(call) = &mut route.behavior else {
        unreachable!()
    };
    let stream = SchemaType::stream(Some(SchemaType::string()));
    call.route_mode = AgentRouteMode::WebSocket;
    call.component_id = harness.component_id;
    call.agent_type = harness.agent_type.type_name.clone();
    call.agent_selection = AgentSelection::Path { index: 0.into() };
    call.method_name = "chat".into();
    call.method_input = compiled_input(InputSchema::parameters([
        NamedField::user_supplied("messages", stream.clone()),
        NamedField::user_supplied("room", SchemaType::string()),
    ]));
    call.method_parameters = vec![MethodParameter::Query {
        query_parameter_name: "room".into(),
        parameter_type: QueryOrHeaderType::Primitive(PathSegmentType::Str),
    }];
    call.expected_agent_response = CompiledOutputSchema {
        graph: SchemaGraph::anonymous(stream.clone()),
        output_schema: OutputSchema::Single(Box::new(stream)),
    };
    let handler = request_handler_with_authority(
        test_resolver(vec![route]),
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ))),
        harness.worker_service.clone(),
        authority,
    );
    let (address, server) = server(CustomApiPoemEndpoint::new(Arc::new(handler))).await;
    let agent = harness
        .add_keyed_agent(
            &AgentKey::new(
                harness.agent_type.type_name.clone(),
                TypedSchemaValue::new(
                    SchemaGraph::anonymous(SchemaType::record(vec![])),
                    SchemaValue::Record { fields: vec![] },
                ),
            )
            .unwrap(),
        )
        .0;
    Chat {
        harness,
        agent,
        address,
        _server: server,
    }
}

impl Chat {
    /// The answer to a handshake: its status, its headers except `date`, and its body.
    async fn handshake(
        &self,
        agent: uuid::Uuid,
        origin: Option<&str>,
    ) -> (StatusCode, Vec<(String, String)>, Vec<u8>) {
        let mut request = format!("ws://{}/chat/{agent}?room=lobby", self.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(http::header::HOST, "example.com".parse().unwrap());
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert(http::header::ORIGIN, origin.parse().unwrap());
        }
        let response = match tokio_tungstenite::connect_async(request).await {
            Ok((_, response)) => response,
            Err(tungstenite::Error::Http(response)) => response,
            Err(error) => panic!("no HTTP answer: {error}"),
        };
        let mut headers = response
            .headers()
            .iter()
            .filter(|(name, _)| *name != http::header::DATE)
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
            .collect::<Vec<_>>();
        headers.sort();
        (
            response.status(),
            headers,
            response.into_body().unwrap_or_default(),
        )
    }

    fn script(
        &self,
        answer: impl FnOnce(Option<AgentId>) -> invocation_response::Response + Send + 'static,
    ) {
        self.harness.native_sessions.lock().unwrap().script = Some(Box::new(|start| {
            let agent = start
                .target_agent_id()
                .and_then(|agent| AgentId::try_from(*agent).ok());
            vec![InvocationResponse {
                response: Some(answer(agent)),
            }]
        }));
    }

    fn accept(&self) {
        self.script(|agent| {
            invocation_response::Response::Accepted(InvocationAccepted {
                agent_id: agent.map(Into::into),
                idempotency_key: Some(INVOCATION.into()),
                attachment_id: Some(uuid::Uuid::from_u128(1).into()),
                attempt_id: Some(uuid::Uuid::from_u128(2).into()),
                callee_fingerprint: Some(uuid::Uuid::from_u128(4).into()),
                epoch: 1,
                environment_id: Some(ENVIRONMENT.into()),
                method_name: Some("chat".into()),
                ..Default::default()
            })
        });
    }

    fn starts(&self) -> usize {
        self.harness.native_sessions.lock().unwrap().starts.len()
    }
}

#[test]
#[timeout("20s")]
async fn the_upgrade_names_the_invocation_and_binds_the_query() {
    let chat = chat(test_route_authority()).await;
    chat.accept();
    let (status, headers, _) = chat
        .handshake(chat.agent, Some("https://client.example"))
        .await;
    assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
    let header = |name: &str| {
        headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.clone())
    };
    assert!(
        header("golem-invocation-id")
            .unwrap()
            .contains(&INVOCATION.to_string())
    );
    assert_eq!(
        header("golem-environment-id"),
        Some(ENVIRONMENT.to_string())
    );

    let sessions = chat.harness.native_sessions.lock().unwrap();
    let Some(Value::RecordValue(input)) = sessions.starts[0].input.clone().unwrap().value else {
        panic!("the method input is a record")
    };
    assert!(matches!(
        input.fields[0].value,
        Some(Value::StreamReference(ref stream)) if stream.stream_id == 0
    ));
    assert_eq!(
        input.fields[1].value,
        Some(Value::StringValue("lobby".into()))
    );
}

#[test]
#[timeout("20s")]
async fn a_denied_handshake_answers_as_one_that_names_an_unknown_agent() {
    let unknown = chat(test_route_authority()).await;
    let unknown_answer = unknown.handshake(uuid::Uuid::from_u128(0xa1), None).await;
    assert_eq!(unknown_answer.0, StatusCode::NOT_FOUND);
    assert_eq!(unknown.starts(), 0);

    // The agent can go between the decision and the start.
    unknown.script(|agent| {
        let error = WorkerExecutorError::AgentNotFound {
            agent_id: agent.unwrap(),
        };
        invocation_response::Response::Rejected(InvocationRejected {
            reason: InvocationRejectionReason::NotFound as i32,
            error: error.to_string(),
            worker_error: Some(error.into()),
            ..Default::default()
        })
    });
    assert_eq!(unknown.handshake(unknown.agent, None).await, unknown_answer);
    assert_eq!(unknown.starts(), 1);

    let denier = Arc::new(RecordingDenier::default());
    let sink = TestAuditSink::keeping();
    let denied = chat(Arc::new(RouteAuthority::new(
        denier.clone(),
        audit_into(sink.clone()),
    )))
    .await;
    denied.accept();
    assert_eq!(denied.handshake(denied.agent, None).await, unknown_answer);
    assert_eq!(denied.starts(), 0);
    assert_eq!(denier.requests.lock().unwrap().len(), 1);
    let records = sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].operation, "invoke-agent");
}

#[test]
#[timeout("20s")]
async fn another_origin_and_a_plain_request_start_nothing() {
    let chat = chat(test_route_authority()).await;
    let (status, headers, _) = chat
        .handshake(chat.agent, Some("https://evil.example"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        headers
            .iter()
            .all(|(name, _)| name != "golem-invocation-id")
    );

    let response = reqwest::Client::new()
        .get(format!(
            "http://{}/chat/{}?room=lobby",
            chat.address, chat.agent
        ))
        .header("host", "example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 426);
    assert_eq!(response.headers()["upgrade"], "websocket");
    assert_eq!(chat.starts(), 0);
}
