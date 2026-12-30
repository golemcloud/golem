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

use super::HostRequest;
use super::external_durable_stream::{
    DurableStreamAppendPayload, DurableStreamAuth, DurableStreamCheckpoint,
    DurableStreamReaderOptions, DurableStreamTransport, DurableStreamWriterOptions,
};
use super::types::{
    SecretSubstitution, SerializableHttpMethod, SerializableP3HttpRequestOptions,
    SerializableP3HttpScheme, SerializableWebsocketError,
    SerializableWebsocketReconstructionPolicy,
};
use crate::model::agent_secret::AgentSecretRevision;
use crate::schema::{IntoTypedSchemaValue, TypedSchemaValue};
use std::collections::HashMap;

fn markers(substitutions: Vec<SecretSubstitution>) -> Vec<String> {
    substitutions
        .into_iter()
        .map(|entry| secret_revision_marker(&entry.path, entry.revision))
        .collect()
}

/// The public form of a secret read: its path and revision, never its value.
pub fn secret_revision_marker(path: &[String], revision: AgentSecretRevision) -> String {
    format!("‹secret {} r{}›", path.join("."), revision.get())
}

#[derive(golem_schema_derive::IntoSchema)]
pub struct PublicP3HttpClientSend {
    request: PublicP3HttpRequest,
}

#[derive(golem_schema_derive::IntoSchema)]
struct PublicP3HttpRequest {
    method: SerializableHttpMethod,
    scheme: Option<SerializableP3HttpScheme>,
    authority: Option<String>,
    path_with_query: Option<String>,
    headers: HashMap<String, Vec<Vec<u8>>>,
    options: Option<SerializableP3HttpRequestOptions>,
    substitutions: Vec<String>,
}

#[derive(golem_schema_derive::IntoSchema)]
pub struct PublicWebsocketConnect {
    url: String,
    headers: Option<Vec<(String, String)>>,
    reconstruction_policy: SerializableWebsocketReconstructionPolicy,
    substitutions: Vec<String>,
    refused: Option<SerializableWebsocketError>,
}

#[derive(golem_schema_derive::IntoSchema)]
pub struct PublicDurableStreamRead {
    resource_id: String,
    options: DurableStreamReaderOptions,
    auth: Option<DurableStreamAuth>,
    substitutions: Vec<String>,
    checkpoint: DurableStreamCheckpoint,
    transport: DurableStreamTransport,
    content_type: Option<String>,
}

#[derive(golem_schema_derive::IntoSchema)]
pub struct PublicDurableStreamAppend {
    resource_id: String,
    options: DurableStreamWriterOptions,
    auth: Option<DurableStreamAuth>,
    substitutions: Vec<String>,
    payload: DurableStreamAppendPayload,
    sequence: u64,
    close: bool,
}

/// Public request projection shared by oplog entries and replay diagnostics.
pub fn host_request_to_public_value(request: HostRequest) -> Result<TypedSchemaValue, String> {
    match request {
        HostRequest::P3HttpClientSend(inner) => {
            let request = inner.request;
            PublicP3HttpClientSend {
                request: PublicP3HttpRequest {
                    method: request.method,
                    scheme: request.scheme,
                    authority: request.authority,
                    path_with_query: request.path_with_query,
                    headers: request.headers,
                    options: request.options,
                    substitutions: markers(request.substitutions),
                },
            }
            .into_typed_schema_value()
        }
        HostRequest::WebsocketConnect(inner) => PublicWebsocketConnect {
            url: inner.url,
            headers: inner.headers,
            reconstruction_policy: inner.reconstruction_policy,
            substitutions: markers(inner.substitutions),
            refused: inner.refused,
        }
        .into_typed_schema_value(),
        HostRequest::DurableStreamRead(inner) => PublicDurableStreamRead {
            resource_id: inner.resource_id,
            options: inner.options,
            auth: inner.auth,
            substitutions: markers(inner.substitutions),
            checkpoint: inner.checkpoint,
            transport: inner.transport,
            content_type: inner.content_type,
        }
        .into_typed_schema_value(),
        HostRequest::DurableStreamAppend(inner) => PublicDurableStreamAppend {
            resource_id: inner.resource_id,
            options: inner.options,
            auth: inner.auth,
            substitutions: markers(inner.substitutions),
            payload: inner.payload,
            sequence: inner.sequence,
            close: inner.close,
        }
        .into_typed_schema_value(),
        other => other.into_typed_schema_value(),
    }
    .map_err(|error| error.to_string())
}
