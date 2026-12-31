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

pub mod api_definition_lookup;
pub mod cache_headers;
pub mod call_agent;
mod call_tool;
mod cors;
pub(crate) mod durable_streams;
pub mod error;
mod file_response;
mod http_completion;
pub(crate) mod http_envelope;
pub mod http_session;
mod immutable_files;
mod live_files;
pub mod model;
mod mounted_dispatch;
pub mod oidc;
pub(crate) mod openapi;
pub mod poem_endpoint;
mod raw_handler;
pub mod request_handler;
mod rich_request;
pub mod route_authority;
pub mod route_resolver;
mod session_from_header_security;
mod web_socket;
pub mod webhooks;

use self::poem_endpoint::CustomApiPoemEndpoint;
use crate::bootstrap::Services;
pub use model::*;
pub use rich_request::RichRequest;

pub fn make_custom_api_endpoint(services: &Services) -> CustomApiPoemEndpoint {
    CustomApiPoemEndpoint::new(services.request_handler.clone())
}
