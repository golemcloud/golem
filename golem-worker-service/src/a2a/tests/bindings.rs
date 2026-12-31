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

use super::operations::{
    Fixture, fixture, invocation, multimodal, page, progress, signed_in, task, task_of, updates,
    with_result,
};
use crate::a2a::bindings::{A2aBindings, A2aResponse};
use golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState as State;
use golem_common::model::authority::{Denial, DesignatedKind};
use golem_common::model::caller::Caller;
use golem_common::model::{AgentId, InvocationId};
use golem_common::schema::multimodal::{standard_multimodal_schema_type, task_update_schema_type};
use http::{StatusCode, header};
use serde_json::{Value, json};
use test_r::test;
use uuid::Uuid;

/// The §5.4 table of GOL-1162: JSON-RPC code, HTTP status, gRPC status and `ErrorInfo` reason.
fn error_table() -> Vec<(i64, u16, String, String)> {
    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../golem-a2a/tests/fixtures/spec-v1.0.1-error-mappings.json"
    ))
    .unwrap();
    rows.into_iter()
        .map(|row| {
            (
                row["jsonrpcCode"].as_i64().unwrap(),
                row["httpStatus"].as_u64().unwrap() as u16,
                row["grpcStatus"].as_str().unwrap().to_string(),
                row["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

impl Fixture {
    fn bindings<'a>(&'a self, caller: &'a Caller) -> A2aBindings<'a> {
        A2aBindings {
            operations: &self.operations,
            served: &self.export,
            caller,
        }
    }

    async fn rpc(&self, method: &str, params: Value) -> A2aResponse {
        self.rpc_as(&Caller::anonymous(), method, params).await
    }

    async fn rpc_as(&self, caller: &Caller, method: &str, params: Value) -> A2aResponse {
        let body = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        self.bindings(caller)
            .json_rpc(&serde_json::to_vec(&body).unwrap())
            .await
    }

    async fn http(&self, verb: &str, path: &str, query: Option<&str>, body: &str) -> A2aResponse {
        self.http_as(&Caller::anonymous(), verb, path, query, body)
            .await
    }

    async fn http_as(
        &self,
        caller: &Caller,
        verb: &str,
        path: &str,
        query: Option<&str>,
        body: &str,
    ) -> A2aResponse {
        self.bindings(caller)
            .http_json(verb, path, query, body.as_bytes())
            .await
    }
}

fn body(response: &A2aResponse) -> Value {
    serde_json::from_slice(&response.body).unwrap()
}

/// The `result` of a JSON-RPC answer.
fn result(response: &A2aResponse) -> Value {
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.headers[header::CONTENT_TYPE], "application/json");
    let body = body(response);
    assert_eq!(body["id"], 7, "the answer keeps the request id");
    assert!(body.get("error").is_none(), "an error answer: {body}");
    body["result"].clone()
}

/// The JSON-RPC `error` of an answer, which is always `200`.
fn rpc_error(response: &A2aResponse) -> Value {
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.headers[header::CONTENT_TYPE], "application/json");
    body(response)["error"].clone()
}

/// The HTTP+JSON body of a successful answer.
fn ok(response: &A2aResponse) -> Value {
    assert_eq!(response.status, StatusCode::OK, "{:?}", body(response));
    assert_eq!(
        response.headers[header::CONTENT_TYPE],
        "application/a2a+json"
    );
    body(response)
}

/// The path of `task`, with its `.` percent-encoded, as a client may send it.
fn path_of(task: &str) -> String {
    format!("/tasks/{}", urlencoding::encode(task).replace('.', "%2E"))
}

fn reason(details: &Value) -> String {
    details.as_array().unwrap().last().unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
async fn the_same_request_on_both_bindings_gives_the_same_task() {
    let fixture = fixture(updates(), false).await;
    let context = fixture.agent(1);
    fixture.known(invocation(1, State::Running, 100));
    fixture.known(invocation(2, State::Running, 200));
    fixture.known(invocation(3, State::Running, 300));
    let updates = || {
        page(
            task_update_schema_type(),
            vec![progress(&["one"]), progress(&["two"]), progress(&["three"])],
            1,
            true,
        )
    };
    fixture.reads((0..6).map(|_| updates()));
    let id = task_of(context, 1);

    let rpc_get = result(
        &fixture
            .rpc("GetTask", json!({"id": id, "historyLength": 2}))
            .await,
    );
    let http_get = ok(&fixture
        .http("GET", &path_of(&id), Some("historyLength=2"), "")
        .await);
    assert_eq!(rpc_get, http_get);
    assert_eq!(
        rpc_get["history"].as_array().unwrap().len(),
        2,
        "historyLength reaches the operation"
    );

    let rpc_list = result(
        &fixture
            .rpc(
                "ListTasks",
                json!({"contextId": context.to_string(), "pageSize": 2, "historyLength": 0}),
            )
            .await,
    );
    let query = format!(
        "contextId={}&pageSize=2&historyLength=0",
        urlencoding::encode(&context.to_string())
    );
    let http_list = ok(&fixture.http("GET", "/tasks", Some(&query), "").await);
    assert_eq!(rpc_list, http_list);
    assert_eq!(rpc_list["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(rpc_list["pageSize"], 2, "pageSize reaches the operation");

    let rpc_cancel = result(&fixture.rpc("CancelTask", json!({"id": id})).await);
    let http_cancel = ok(&fixture
        .http("POST", &format!("{}:cancel", path_of(&id)), None, "")
        .await);
    assert_eq!(rpc_cancel, http_cancel);
    assert_eq!(rpc_cancel["status"]["state"], "TASK_STATE_WORKING");
    assert_eq!(
        fixture.harness.invocations.lock().unwrap().cancels,
        vec![InvocationId(Uuid::from_u128(1))],
        "both bindings cancel the same task; the repeat asks nothing"
    );
}

#[test]
async fn send_message_on_both_bindings_starts_the_same_invocation_and_returns_at_once() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    // Neither session finishes, so only an answer at acceptance returns.
    fixture.starts(invocation(2, State::Running, 200), false);
    fixture.starts(invocation(2, State::Running, 200), false);
    let request = json!({
        "message": {
            "messageId": "m-1",
            "contextId": context.to_string(),
            "role": "ROLE_USER",
            "parts": [{"text": "hello"}],
        },
        "configuration": {"returnImmediately": true},
    });

    let rpc = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fixture.rpc("SendMessage", request.clone()),
    )
    .await
    .expect("returnImmediately answers at acceptance on JSON-RPC");
    let http = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fixture.http(
            "POST",
            "/message:send",
            None,
            &serde_json::to_string(&request).unwrap(),
        ),
    )
    .await
    .expect("returnImmediately answers at acceptance on HTTP+JSON");

    let rpc = result(&rpc);
    assert_eq!(rpc, ok(&http));
    assert_eq!(rpc["task"]["id"], task_of(context, 2));
    assert_eq!(rpc["task"]["status"]["state"], "TASK_STATE_WORKING");
    // Each attempt has its own attempt and request ID.
    let sessions: Vec<_> = fixture
        .sessions()
        .into_iter()
        .map(|mut start| {
            start.attempt_id = None;
            start.request_key = None;
            start
        })
        .collect();
    assert_eq!(sessions.len(), 2);
    assert_eq!(
        sessions[0], sessions[1],
        "both bindings invoke the handler with the same arguments and key"
    );
}

#[test]
async fn json_rpc_framing_errors_keep_their_own_codes() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let anonymous = Caller::anonymous();
    let bindings = fixture.bindings(&anonymous);

    let unknown = rpc_error(&fixture.rpc("Frobnicate", json!({})).await);
    let batch = body(
        &bindings
            .json_rpc(br#"[{"jsonrpc":"2.0","id":1,"method":"GetTask","params":{"id":"x"}}]"#)
            .await,
    );
    let not_json = bindings
        .json_rpc(b"{\"jsonrpc\": \"2.0\", \"id\": 3,")
        .await;
    let wrong_params = rpc_error(&fixture.rpc("GetTask", json!({"id": 5})).await);
    let array_params = rpc_error(&fixture.rpc("GetTask", json!(["x"])).await);

    assert_eq!(unknown["code"], -32601);
    assert_eq!(batch["error"]["code"], -32600);
    assert_eq!(batch["id"], Value::Null, "a batch has no single id");
    for framing in [&batch, &body(&not_json)] {
        assert!(
            !framing.to_string().contains("timestamp"),
            "a framing error has no time in it: {framing}"
        );
    }
    assert_eq!(not_json.status, StatusCode::OK);
    assert_eq!(body(&not_json)["error"]["code"], -32700);
    assert_eq!(
        body(&not_json)["id"],
        Value::Null,
        "a body that is not JSON has no trustworthy id"
    );
    assert_eq!(wrong_params["code"], -32602);
    assert_eq!(array_params["code"], -32602);
    assert!(
        fixture.authorizer.requests.lock().unwrap().is_empty(),
        "a request that does not decode reaches no operation"
    );
}

#[test]
async fn http_json_rejects_a_malformed_request_before_the_operation() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = AgentId::from_parts(fixture.harness.type_id.into(), 1).to_string();
    let fixture = &fixture;
    let list = async |query: String| fixture.http("GET", "/tasks", Some(&query), "").await;

    let not_json = fixture.http("POST", "/message:send", None, "{").await;
    let page_size = list(format!("contextId={context}&pageSize=many")).await;
    let status = list(format!("contextId={context}&includeArtifacts=yes")).await;
    let twice = list(format!("contextId={context}&pageSize=1&pageSize=2")).await;
    let unknown_route = fixture.http("GET", "/nothing", None, "").await;

    let code =
        |response: &A2aResponse| (response.status, reason(&body(response)["error"]["details"]));
    assert_eq!(
        code(&not_json),
        (StatusCode::BAD_REQUEST, "PARSE_ERROR".to_string())
    );
    for response in [&page_size, &status, &twice] {
        assert_eq!(
            code(response),
            (StatusCode::BAD_REQUEST, "INVALID_PARAMS".to_string())
        );
    }
    assert_eq!(
        code(&unknown_route),
        (StatusCode::NOT_IMPLEMENTED, "METHOD_NOT_FOUND".to_string())
    );
    assert!(fixture.authorizer.requests.lock().unwrap().is_empty());
}

#[test]
async fn push_config_methods_are_not_supported_on_both_bindings() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let task = path_of(&task_of(fixture.agent(1), 1));

    for method in [
        "CreateTaskPushNotificationConfig",
        "GetTaskPushNotificationConfig",
        "ListTaskPushNotificationConfigs",
        "DeleteTaskPushNotificationConfig",
    ] {
        assert_eq!(
            rpc_error(&fixture.rpc(method, json!({})).await)["code"],
            -32003,
            "{method}"
        );
    }
    for (verb, path) in [
        ("POST", format!("{task}/pushNotificationConfigs")),
        ("GET", format!("{task}/pushNotificationConfigs/c-1")),
        ("GET", format!("{task}/pushNotificationConfigs")),
        ("DELETE", format!("{task}/pushNotificationConfigs/c-1")),
    ] {
        let response = fixture.http(verb, &path, None, "{}").await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{verb} {path}");
        assert_eq!(
            reason(&body(&response)["error"]["details"]),
            "PUSH_NOTIFICATION_NOT_SUPPORTED",
            "{verb} {path}"
        );
    }
    assert!(fixture.authorizer.requests.lock().unwrap().is_empty());
}

/// Each request of `requests`, answered while `denial` hides its target, and again once the
/// target is gone and nothing is denied.
async fn hidden_and_missing(
    fixture: &Fixture,
    denial: Denial,
    remove: impl FnOnce(),
    request: impl AsyncFn(&Fixture) -> (A2aResponse, A2aResponse),
) {
    fixture.deny(denial.clone());
    let hidden = request(fixture).await;
    *fixture.authorizer.deny.lock().unwrap() = None;
    remove();
    let missing = request(fixture).await;

    assert_eq!(
        hidden.0, missing.0,
        "JSON-RPC: a target hidden by {denial:?} and a missing one give the same bytes"
    );
    assert_eq!(
        hidden.1, missing.1,
        "HTTP+JSON: a target hidden by {denial:?} and a missing one give the same bytes"
    );
}

#[test]
async fn a_hidden_task_and_a_missing_task_give_the_same_bytes() {
    for denial in [
        Denial::Forbidden {
            missing_grant: None,
        },
        Denial::LooksUnknown {
            kind: DesignatedKind::Task,
        },
    ] {
        let fixture = fixture(standard_multimodal_schema_type(), false).await;
        let context = fixture.agent(1);
        fixture.known(invocation(1, State::Running, 100));
        let id = task_of(context, 1);
        hidden_and_missing(
            &fixture,
            denial,
            || {
                fixture
                    .harness
                    .invocations
                    .lock()
                    .unwrap()
                    .invocations
                    .clear()
            },
            async |fixture: &Fixture| {
                let rpc = fixture.rpc("GetTask", json!({"id": id})).await;
                let http = fixture.http("GET", &path_of(&id), None, "").await;
                assert_eq!(rpc_error(&rpc)["code"], -32001);
                assert_eq!(http.status, StatusCode::NOT_FOUND);
                (rpc, http)
            },
        )
        .await;
    }
}

#[test]
async fn a_hidden_context_and_a_missing_context_give_the_same_bytes() {
    for denial in [
        Denial::Forbidden {
            missing_grant: None,
        },
        Denial::LooksUnknown {
            kind: DesignatedKind::Agent,
        },
    ] {
        let fixture = fixture(standard_multimodal_schema_type(), false).await;
        let context = fixture.agent(1);
        let request = json!({
            "message": {
                "messageId": "m-1",
                "contextId": context.to_string(),
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}],
            },
        });
        hidden_and_missing(
            &fixture,
            denial,
            || {
                fixture.harness.metadata.lock().unwrap().remove(&context);
            },
            async |fixture: &Fixture| {
                let rpc = fixture.rpc("SendMessage", request.clone()).await;
                let http = fixture
                    .http(
                        "POST",
                        "/message:send",
                        None,
                        &serde_json::to_string(&request).unwrap(),
                    )
                    .await;
                let error = rpc_error(&rpc);
                assert_eq!(
                    (error["code"].clone(), error["message"].clone()),
                    (json!(-32602), json!("unknown contextId"))
                );
                assert_eq!(http.status, StatusCode::BAD_REQUEST);
                (rpc, http)
            },
        )
        .await;
        assert!(fixture.sessions().is_empty(), "nothing is invoked");
    }
}

#[test]
async fn sign_in_and_forbidden_answer_with_their_http_status_on_both_bindings() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let first = json!({
        "message": {"messageId": "m-1", "role": "ROLE_USER", "parts": [{"text": "hello"}]},
    });
    let first_text = serde_json::to_string(&first).unwrap();

    fixture.deny(Denial::SignInRequired { scheme: None });
    let sign_in = [
        fixture.rpc("SendMessage", first.clone()).await,
        fixture
            .http("POST", "/message:send", None, &first_text)
            .await,
    ];
    fixture.deny(Denial::Forbidden {
        missing_grant: None,
    });
    let forbidden = [
        fixture
            .rpc_as(&signed_in(), "SendMessage", first.clone())
            .await,
        fixture
            .http_as(&signed_in(), "POST", "/message:send", None, &first_text)
            .await,
    ];

    for response in &sign_in {
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers[header::WWW_AUTHENTICATE], "Bearer");
        assert!(response.body.is_empty());
    }
    for response in &forbidden {
        assert_eq!(
            response.status,
            StatusCode::FORBIDDEN,
            "a type-level create may answer 403"
        );
        assert!(
            response.headers.is_empty() && response.body.is_empty(),
            "no detail"
        );
    }
    assert!(fixture.harness.creates.calls.lock().unwrap().is_empty());
}

#[test]
async fn the_error_answers_follow_the_specification_table() {
    let fixture = fixture(standard_multimodal_schema_type(), false).await;
    let context = fixture.agent(1);
    fixture.known(with_result(
        invocation(1, State::Completed, 100),
        multimodal(&["done"]),
    ));
    let finished = task_of(context, 1);
    let missing = task(context, 9).to_string();
    let message = json!({
        "message": {"messageId": "m-1", "role": "ROLE_USER", "parts": [{"text": "hello"}]},
    });

    // One error of each kind that the surface answers, on both bindings.
    let answers = [
        (
            fixture.rpc("GetTask", json!({"id": missing})).await,
            fixture.http("GET", &path_of(&missing), None, "").await,
        ),
        (
            fixture.rpc("CancelTask", json!({"id": finished})).await,
            fixture
                .http("POST", &format!("{}:cancel", path_of(&finished)), None, "")
                .await,
        ),
        (
            fixture
                .rpc("GetTaskPushNotificationConfig", json!({}))
                .await,
            fixture
                .http(
                    "GET",
                    &format!("{}/pushNotificationConfigs", path_of(&finished)),
                    None,
                    "",
                )
                .await,
        ),
        (
            fixture.rpc("SendStreamingMessage", message.clone()).await,
            fixture
                .http(
                    "POST",
                    "/message:stream",
                    None,
                    &serde_json::to_string(&message).unwrap(),
                )
                .await,
        ),
    ];

    let table = error_table();
    for (rpc, http) in &answers {
        let rpc = rpc_error(rpc);
        let code = rpc["code"].as_i64().unwrap();
        let (_, status, grpc, expected_reason) = table
            .iter()
            .find(|(row, ..)| *row == code)
            .unwrap_or_else(|| panic!("{code} is in the table"));
        let http_body = body(http);
        assert_eq!(http.status.as_u16(), *status, "{code}");
        assert_eq!(http_body["error"]["code"], *status, "{code}");
        assert_eq!(http_body["error"]["status"], grpc.as_str(), "{code}");
        assert_eq!(&reason(&http_body["error"]["details"]), expected_reason);
        assert_eq!(&reason(&rpc["data"]), expected_reason, "{code}");
        assert_eq!(
            rpc["message"], http_body["error"]["message"],
            "both bindings give the same message"
        );
        assert!(
            !rpc.to_string().contains("timestamp"),
            "an error answer has no time in it: {rpc}"
        );
    }
    assert_eq!(
        answers
            .iter()
            .map(|(rpc, _)| rpc_error(rpc)["code"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![-32001, -32002, -32003, -32004]
    );
}
