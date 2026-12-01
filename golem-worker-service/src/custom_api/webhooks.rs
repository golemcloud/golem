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

use super::RichRequest;
use super::error::RequestHandlerError;
use super::route_resolver::ResolvedRouteEntry;
use super::{ParsedRequestBody, RouteExecutionResult};
use crate::custom_api::ResponseBody;
use crate::service::worker::WorkerService;
use golem_common::schema::SchemaGraph;
use golem_common::schema::schema_type::{BinaryRestrictions, SchemaType};
use golem_service_base::custom_api::{AgentWebhookId, CompiledSchema, RequestBodySchema};
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use http::StatusCode;
use std::sync::Arc;

/// A webhook callback's answer with no headers and no body, such as the `404` of an unknown or
/// forged webhook ID.
pub fn empty_response(status: StatusCode) -> RouteExecutionResult {
    RouteExecutionResult {
        status,
        headers: http::HeaderMap::new(),
        body: ResponseBody::NoBody,
    }
}

pub struct WebhookCallbackHandler {
    worker_service: Arc<WorkerService>,
    hmac_key: Vec<u8>,
}

impl WebhookCallbackHandler {
    pub fn new(worker_service: Arc<WorkerService>, hmac_key: Vec<u8>) -> Self {
        Self {
            worker_service,
            hmac_key,
        }
    }

    pub async fn handle_webhook_callback_behaviour(
        &self,
        request: &mut RichRequest,
        resolved_route: &ResolvedRouteEntry,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let webhook_id_segment = resolved_route.captured_path_parameters.first().ok_or(
            RequestHandlerError::invariant_violated(
                "no variable path segments for webhook callback ",
            ),
        )?;

        let webhook_id = AgentWebhookId::from_base64_url(webhook_id_segment).map_err(|_| {
            RequestHandlerError::ValueParsingFailed {
                value: webhook_id_segment.clone(),
                expected: "AgentWebhookId",
            }
        })?;

        // check that worker-executor signed the webhook id. If this fails it means createWebhook was not called / the webhook was created manually.
        // return 404 as logically the webhook resource does not exist in this case;
        let environment_id = resolved_route.route.environment_id;
        if !webhook_id.verify_checksum(environment_id, &self.hmac_key) {
            tracing::warn!("Received webhook callback with incorrect checksum");
            return Ok(empty_response(StatusCode::NOT_FOUND));
        }

        let promise_id = webhook_id.into_promise_id();

        let body = request
            .parse_request_body(&RequestBodySchema::BinaryBody {
                expected: CompiledSchema {
                    graph: SchemaGraph::anonymous(
                        SchemaType::binary(BinaryRestrictions::default()),
                    ),
                },
            })
            .await?;

        let ParsedRequestBody::UnstructuredBinary(mut body_data) = body else {
            return Err(RequestHandlerError::invariant_violated(
                "Binary body parsing yielded wrong type",
            ));
        };

        let body_binary = body_data.take().map(|bs| bs.data).unwrap_or_default();

        let auth_ctx = AuthCtx::System;

        tracing::debug!("Completing promise due to webhook_callback: {promise_id}");
        self.worker_service
            .complete_promise(
                environment_id,
                promise_id,
                body_binary,
                auth_ctx,
                Surface::HttpRoute,
            )
            .await?;

        Ok(RouteExecutionResult {
            status: StatusCode::NO_CONTENT,
            headers: http::HeaderMap::new(),
            body: ResponseBody::NoBody,
        })
    }
}
