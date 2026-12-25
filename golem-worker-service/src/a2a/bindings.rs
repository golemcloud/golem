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

//! The JSON-RPC and the HTTP+JSON binding of the A2A operations (A2A v1.0.1 §9, §11). Each
//! binding decodes one request into one [`A2aOperations`] call and encodes its answer as an
//! [`A2aResponse`], which the route writes out unchanged.
//!
//! An error body carries no timestamp, so two answers of the same error are the same bytes.
//! This keeps a denied task and a missing task indistinguishable (5.3 Rule 21).

use super::denial::A2aFailure;
use super::operations::{A2aExport, A2aOperations};
use golem_a2a::a2a::errordetails::ERROR_INFO_TYPE;
use golem_a2a::a2a::jsonrpc::methods;
use golem_a2a::a2a::{
    A2AError, CancelTaskRequest, GetTaskRequest, ListTasksRequest, SendMessageRequest,
};
use golem_a2a::http::{encode_error, match_route};
use golem_a2a::jsonrpc::{JsonRpcError, JsonRpcResponse, parse_request};
use golem_a2a::wire::{WirePayload, from_value, to_value};
use golem_a2a::{MEDIA_TYPE, ProtoJsonPayloadError};
use golem_common::model::caller::Caller;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use serde_json::{Map, Value};

/// The answer of a binding, before the route writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

/// The media type of the JSON-RPC binding (§9.1); HTTP+JSON uses [`MEDIA_TYPE`] (§11.1).
const JSON_RPC_MEDIA_TYPE: &str = "application/json";

impl A2aResponse {
    /// A JSON answer of `media_type`. Its object keys are sorted, so the bytes of one answer do
    /// not depend on the order in which upstream builds its error details.
    fn json(status: StatusCode, media_type: &'static str, mut body: Value) -> Self {
        body.sort_all_objects();
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
        Self {
            status,
            headers,
            body: serde_json::to_vec(&body).expect("a JSON value always encodes"),
        }
    }

    fn empty(status: StatusCode) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }
    }

    /// The answer of a failure that is not an A2A error. Authentication and authorization
    /// happen at the HTTP layer of both bindings, so both answer them the same way.
    fn transport(failure: &A2aFailure) -> Option<Self> {
        match failure {
            A2aFailure::Protocol(_) => None,
            A2aFailure::SignInRequired(_) => {
                let mut response = Self::empty(StatusCode::UNAUTHORIZED);
                response
                    .headers
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                Some(response)
            }
            A2aFailure::Forbidden => Some(Self::empty(StatusCode::FORBIDDEN)),
            A2aFailure::Unavailable { retry_after } => {
                let mut response = Self::empty(StatusCode::SERVICE_UNAVAILABLE);
                // A delay under a second must not read as "retry at once".
                let seconds = retry_after.as_secs_f64().ceil().max(1.0) as u64;
                response
                    .headers
                    .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
                Some(response)
            }
        }
    }
}

/// The A2A operations of one exported agent type, for one caller.
pub struct A2aBindings<'a> {
    pub operations: &'a A2aOperations,
    pub served: &'a A2aExport,
    pub caller: &'a Caller,
}

impl A2aBindings<'_> {
    /// Answers one JSON-RPC request `body`. A protocol error answers `200` with a JSON-RPC
    /// error, as §9.5 says; a body that is not JSON answers `-32700` with `id: null`, and a
    /// batch answers `-32600`.
    pub async fn json_rpc(&self, body: &[u8]) -> A2aResponse {
        let request = match parse_request(body) {
            Ok(request) => request,
            Err(mut response) => {
                response.error = response.error.map(without_timestamp);
                return jsonrpc_answer(&response);
            }
        };
        let id = request.id;
        match self
            .dispatch_json_rpc(&request.method, request.params)
            .await
        {
            Ok(result) => jsonrpc_answer(&JsonRpcResponse::success(id, result)),
            Err(failure) => match A2aResponse::transport(&failure) {
                Some(response) => response,
                None => jsonrpc_answer(&JsonRpcResponse::error(id, jsonrpc_error(failure))),
            },
        }
    }

    async fn dispatch_json_rpc(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, A2aFailure> {
        let params = || match params {
            Some(params @ Value::Object(_)) => Ok(params),
            _ => Err(A2aFailure::Protocol(A2AError::invalid_params(
                "params must be an object",
            ))),
        };
        match method {
            methods::SEND_MESSAGE => self.send_message(decode(params()?)?).await,
            methods::GET_TASK => self.get_task(decode(params()?)?).await,
            methods::LIST_TASKS => self.list_tasks(decode(params()?)?).await,
            methods::CANCEL_TASK => self.cancel_task(decode(params()?)?).await,
            other => Err(unanswered(other)),
        }
    }

    /// Answers one HTTP+JSON request. `path` is relative to the A2A base path and still
    /// percent-encoded, and `query` is the raw query string without `?`. An A2A error answers
    /// with its §5.4 status and the §11.6 error body.
    pub async fn http_json(
        &self,
        verb: &str,
        path: &str,
        query: Option<&str>,
        body: &[u8],
    ) -> A2aResponse {
        match self.dispatch_http_json(verb, path, query, body).await {
            Ok(result) => A2aResponse::json(StatusCode::OK, MEDIA_TYPE, result),
            Err(failure) => A2aResponse::transport(&failure).unwrap_or_else(|| {
                let error = protocol_error(failure);
                let status = StatusCode::from_u16(error.http_status_code())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                match encode_error(&error) {
                    Ok(body) => A2aResponse::json(status, MEDIA_TYPE, body),
                    Err(_) => A2aResponse::empty(StatusCode::INTERNAL_SERVER_ERROR),
                }
            }),
        }
    }

    async fn dispatch_http_json(
        &self,
        verb: &str,
        path: &str,
        query: Option<&str>,
        body: &[u8],
    ) -> Result<Value, A2aFailure> {
        let route = match_route(verb, path).ok_or_else(|| {
            A2aFailure::Protocol(A2AError::method_not_found(&format!("{verb} {path}")))
        })?;
        let task_id = route
            .task_id
            .map(|id| {
                urlencoding::decode(id)
                    .map(|id| id.into_owned())
                    .map_err(|_| A2aFailure::Protocol(A2AError::invalid_params("invalid task id")))
            })
            .transpose()?;
        match route.route.method {
            methods::SEND_MESSAGE => {
                self.send_message(decode(Value::Object(body_object(body, false)?))?)
                    .await
            }
            methods::GET_TASK => {
                let mut fields = query_fields(query)?;
                fields.insert("id".into(), Value::String(task_id.unwrap_or_default()));
                self.get_task(decode(Value::Object(fields))?).await
            }
            methods::LIST_TASKS => {
                let fields = query_fields(query)?;
                self.list_tasks(decode(Value::Object(fields))?).await
            }
            methods::CANCEL_TASK => {
                let mut fields = body_object(body, true)?;
                fields.insert("id".into(), Value::String(task_id.unwrap_or_default()));
                self.cancel_task(decode(Value::Object(fields))?).await
            }
            other => Err(unanswered(other)),
        }
    }

    async fn send_message(&self, request: SendMessageRequest) -> Result<Value, A2aFailure> {
        let response = self
            .operations
            .send_message(self.served, self.caller, request)
            .await?;
        encode(&response)
    }

    async fn get_task(&self, request: GetTaskRequest) -> Result<Value, A2aFailure> {
        encode(
            &self
                .operations
                .get_task(self.served, self.caller, request)
                .await?,
        )
    }

    async fn list_tasks(&self, request: ListTasksRequest) -> Result<Value, A2aFailure> {
        encode(
            &self
                .operations
                .list_tasks(self.served, self.caller, request)
                .await?,
        )
    }

    async fn cancel_task(&self, request: CancelTaskRequest) -> Result<Value, A2aFailure> {
        encode(
            &self
                .operations
                .cancel_task(self.served, self.caller, request)
                .await?,
        )
    }
}

/// The answer of a valid A2A method that the surface does not serve: push notification
/// configs (inbound push is not in 2.0), streaming (the card says `streaming: false`) and the
/// extended card (the card offers none). Any other name is an unknown method.
fn unanswered(method: &str) -> A2aFailure {
    match method {
        methods::CREATE_PUSH_CONFIG
        | methods::GET_PUSH_CONFIG
        | methods::LIST_PUSH_CONFIGS
        | methods::DELETE_PUSH_CONFIG => A2aOperations::push_notification_config(),
        methods::SEND_STREAMING_MESSAGE | methods::SUBSCRIBE_TO_TASK => A2aFailure::Protocol(
            A2AError::unsupported_operation("streaming is not supported"),
        ),
        methods::GET_EXTENDED_AGENT_CARD => A2aFailure::Protocol(A2AError::unsupported_operation(
            "the agent has no extended card",
        )),
        other => A2aFailure::Protocol(A2AError::method_not_found(other)),
    }
}

fn decode<T: WirePayload>(value: Value) -> Result<T, A2aFailure> {
    from_value(value)
        .map_err(|error| A2aFailure::Protocol(A2AError::invalid_params(error.to_string())))
}

fn encode<T: WirePayload>(value: &T) -> Result<Value, A2aFailure> {
    to_value(value).map_err(|error: ProtoJsonPayloadError| {
        A2aFailure::internal(format!("the answer could not be encoded: {error}"))
    })
}

/// The JSON object of a request body. An empty body is an empty object when `optional`.
fn body_object(body: &[u8], optional: bool) -> Result<Map<String, Value>, A2aFailure> {
    if optional && body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Err(A2aFailure::Protocol(A2AError::invalid_request(
            "the body must be a JSON object",
        ))),
        Err(error) => Err(A2aFailure::Protocol(A2AError::parse_error(
            error.to_string(),
        ))),
    }
}

/// The query parameters as the ProtoJSON fields of a request, each at most once. Integers and
/// booleans are decoded here, because ProtoJSON reads them only as JSON numbers and booleans.
/// The request decoder treats an unknown name as it treats an unknown body field.
fn query_fields(query: Option<&str>) -> Result<Map<String, Value>, A2aFailure> {
    let invalid = |message: String| A2aFailure::Protocol(A2AError::invalid_params(message));
    let mut fields = Map::new();
    for (name, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        let value = match name.as_ref() {
            "pageSize" | "historyLength" => value
                .parse::<i32>()
                .map(Value::from)
                .map_err(|_| invalid(format!("{name} must be an integer")))?,
            "includeArtifacts" => match value.as_ref() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(invalid(format!("{name} must be true or false"))),
            },
            _ => Value::String(value.into_owned()),
        };
        if fields.insert(name.into_owned(), value).is_some() {
            return Err(invalid("a query parameter appears twice".into()));
        }
    }
    Ok(fields)
}

fn protocol_error(failure: A2aFailure) -> A2AError {
    match failure {
        A2aFailure::Protocol(error) => error,
        other => A2AError::internal(format!("unexpected failure: {other:?}")),
    }
}

fn jsonrpc_error(failure: A2aFailure) -> JsonRpcError {
    without_timestamp(protocol_error(failure).to_jsonrpc_error())
}

/// Removes the time of the answer from the `ErrorInfo` detail, which upstream always adds.
fn without_timestamp(mut error: JsonRpcError) -> JsonRpcError {
    if let Some(Value::Array(details)) = &mut error.data {
        for detail in details.iter_mut().filter_map(Value::as_object_mut) {
            if detail.get("@type").and_then(Value::as_str) != Some(ERROR_INFO_TYPE) {
                continue;
            }
            if let Some(Value::Object(metadata)) = detail.get_mut("metadata") {
                metadata.remove("timestamp");
                if metadata.is_empty() {
                    detail.remove("metadata");
                }
            }
        }
    }
    error
}

fn jsonrpc_answer(response: &JsonRpcResponse) -> A2aResponse {
    A2aResponse::json(
        StatusCode::OK,
        JSON_RPC_MEDIA_TYPE,
        serde_json::to_value(response).expect("a JSON-RPC response always encodes"),
    )
}
