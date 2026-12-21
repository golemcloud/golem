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

use axum::Router;
use axum::body::Body;
use axum::response::IntoResponse;
use axum::routing::get;
use http::Response;
use prometheus::{Encoder, Registry, TextEncoder};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tracing::{Instrument, info};

fn health_and_metrics_routes(registry: Registry, body_message: &'static str) -> Router {
    Router::new()
        .route("/healthcheck", get(move || async move { body_message }))
        .route(
            "/metrics",
            get(move || async move { prometheus_metrics(registry.clone()) }),
        )
}

async fn serve_routes(
    addr: SocketAddr,
    app: Router,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> Result<u16, anyhow::Error> {
    serve_routes_on(crate::net::bind_tcp_listener(addr)?, app, join_set)
}

fn serve_routes_on(
    listener: tokio::net::TcpListener,
    app: Router,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> Result<u16, anyhow::Error> {
    let local_addr = listener.local_addr()?;

    join_set.spawn(
        async move {
            axum::serve(listener, app).await?;
            Ok(())
        }
        .in_current_span(),
    );

    info!("Health and metrics server started on ports: http: {local_addr}");

    Ok(local_addr.port())
}

/// [`start_health_and_metrics_server`] on a listener that the caller has bound.
pub fn start_health_and_metrics_server_on(
    listener: tokio::net::TcpListener,
    registry: Registry,
    body_message: &'static str,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> Result<u16, anyhow::Error> {
    serve_routes_on(
        listener,
        health_and_metrics_routes(registry, body_message),
        join_set,
    )
}

pub async fn start_health_and_metrics_server(
    addr: SocketAddr,
    registry: Registry,
    body_message: &'static str,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> Result<u16, anyhow::Error> {
    serve_routes(
        addr,
        health_and_metrics_routes(registry, body_message),
        join_set,
    )
    .await
}

/// [`start_health_and_metrics_server`] with a readiness route: `/readyz` answers 200 while `ready`
/// returns true and 503 otherwise. `/healthcheck` stays the liveness check.
pub async fn start_health_metrics_and_readiness_server(
    addr: SocketAddr,
    registry: Registry,
    body_message: &'static str,
    ready: impl Fn() -> bool + Clone + Send + Sync + 'static,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> Result<u16, anyhow::Error> {
    let app = health_and_metrics_routes(registry, body_message).route(
        "/readyz",
        get(move || {
            let ready = ready.clone();
            async move {
                if ready() {
                    (http::StatusCode::OK, "ready")
                } else {
                    (http::StatusCode::SERVICE_UNAVAILABLE, "not ready")
                }
            }
        }),
    );
    serve_routes(addr, app, join_set).await
}

pub fn prometheus_metrics(registry: Registry) -> impl IntoResponse {
    let encoder = TextEncoder::new();
    let mut buffer = Vec::new();

    let metric_families = registry.gather();
    encoder.encode(&metric_families, &mut buffer).unwrap();

    Response::builder()
        .header("Content-Type", encoder.format_type())
        .body(Body::from(buffer))
        .unwrap()
}

/// Installs the process-global metrics recorder and starts reporting metrics for `runtime`, under
/// the `golem_tokio_` prefix of the catalog.
///
/// This must be called at most once by the owner of a process, regardless of how many services
/// share the runtime.
pub fn install_runtime_metrics(
    runtime: Handle,
    registry: Registry,
    sampling_interval: Duration,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) {
    golem_service_support::metrics::catalog::register_process_metrics(&registry);

    let recorder = match metrics_prometheus::Recorder::builder()
        .with_registry(registry)
        .try_build_and_install()
    {
        Ok(recorder) => recorder,
        Err(err) => {
            tracing::warn!(
                "Failed to install tokio runtime metrics recorder, runtime metrics will not be exported: {err}"
            );
            return;
        }
    };

    let reporter = tokio_metrics::RuntimeMetricsReporterBuilder::default()
        .with_interval(sampling_interval)
        .with_metrics_transformer(|name| {
            metrics::Key::from_name(name.replacen(
                "tokio_",
                golem_service_support::metrics::catalog::TOKIO_RUNTIME.prefix,
                1,
            ))
        });

    join_set.spawn_on(
        async move {
            reporter.describe_and_run().await;
            drop(recorder);
            Ok(())
        },
        &runtime,
    );
}
