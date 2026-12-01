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

//! A registry that answers only `GetGolemIssuer`, which the shard manager calls before it serves.
//! Every other call is answered `UNAVAILABLE`, as by a registry that is not running.

use golem_api_grpc::proto::golem::registry::v1::{
    GetGolemIssuerResponse, GetGolemIssuerSuccessResponse, get_golem_issuer_response,
};
use golem_service_base::clients::registry::GrpcRegistryServiceConfig;
use prost::Message;
use std::sync::OnceLock;
use std::time::Duration;

const GOLEM_ISSUER: &str = "https://issuer.golem-test.example";

/// The registry client configuration of a shard manager under test.
pub fn config() -> GrpcRegistryServiceConfig {
    GrpcRegistryServiceConfig {
        host: "127.0.0.1".to_string(),
        port: port(),
        ..GrpcRegistryServiceConfig::default()
    }
}

/// The configuration of a registry that refuses connections until `delay` has passed, as a
/// registry that is still starting, and then answers like [`config`].
pub fn config_answering_after(delay: Duration) -> GrpcRegistryServiceConfig {
    // Bound and released to find a free port; nothing listens on it until the delay ends.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        serve(std::net::TcpListener::bind(("127.0.0.1", port)).unwrap());
    });
    GrpcRegistryServiceConfig {
        host: "127.0.0.1".to_string(),
        port,
        ..GrpcRegistryServiceConfig::default()
    }
}

/// Started once per process, on its own thread and runtime, so that it outlives the runtime of
/// the test that first asks for it.
fn port() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || serve(listener));
        port
    })
}

fn serve(listener: std::net::TcpListener) {
    listener.set_nonblocking(true).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let app = axum::Router::new().fallback(answer);
            axum::serve(listener, app).await.unwrap();
        });
}

async fn answer(uri: axum::http::Uri) -> axum::http::Response<axum::body::Body> {
    let response = axum::http::Response::builder().header("content-type", "application/grpc");
    if uri.path() != "/golem.registry.v1.RegistryService/GetGolemIssuer" {
        return response
            .header("grpc-status", "14")
            .body(axum::body::Body::empty())
            .unwrap();
    }
    let message = GetGolemIssuerResponse {
        result: Some(get_golem_issuer_response::Result::Success(
            GetGolemIssuerSuccessResponse {
                golem_issuer: GOLEM_ISSUER.to_string(),
            },
        )),
    }
    .encode_to_vec();
    let mut body = vec![0];
    body.extend_from_slice(&(message.len() as u32).to_be_bytes());
    body.extend_from_slice(&message);
    response
        .header("grpc-status", "0")
        .body(axum::body::Body::from(body))
        .unwrap()
}
