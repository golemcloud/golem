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

//! Quota test helpers: a local call counter and the quota resource definitions.

use axum::Router;
use axum::routing::get;
use golem_client::api::RegistryServiceClient;
use golem_common::model::quota::{
    EnforcementAction, ResourceCapacityLimit, ResourceDefinition, ResourceDefinitionCreation,
    ResourceLimit, ResourceName, ResourceRateLimit, TimePeriod,
};
use golem_test_framework::dsl::poll_until;
use golem_test_framework::local_http::LocalHttpServer;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How often [`CallCounter::wait_for`] reads the count.
const COUNT_POLL: Duration = Duration::from_millis(100);

/// A local HTTP server on all interfaces whose `GET /call` route counts its requests. The
/// quota test components call it once per reserved unit. Dropping it stops the server.
pub struct CallCounter {
    server: LocalHttpServer,
    received: Arc<AtomicU64>,
}

impl CallCounter {
    pub async fn start() -> anyhow::Result<Self> {
        let received = Arc::new(AtomicU64::new(0));
        let counter = received.clone();
        let router = Router::new().route(
            "/call",
            get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }
            }),
        );
        let server = LocalHttpServer::serve_on_all_interfaces(router).await?;
        Ok(Self { server, received })
    }

    pub fn port(&self) -> u16 {
        self.server.port()
    }

    /// The number of requests received so far.
    pub fn count(&self) -> u64 {
        self.received.load(Ordering::SeqCst)
    }

    /// Waits until exactly `expected` requests arrived. Fails at once when more arrived.
    pub async fn wait_for(&self, expected: u64, timeout: Duration) -> anyhow::Result<()> {
        poll_until(
            timeout,
            COUNT_POLL,
            format!("{expected} HTTP requests"),
            || async {
                let count = self.count();
                anyhow::ensure!(
                    count <= expected,
                    "expected exactly {expected} HTTP requests, received {count}"
                );
                Ok(if count == expected {
                    Ok(())
                } else {
                    Err(format!("received {count}"))
                })
            },
        )
        .await
    }
}

/// Creates the capacity resource `name` in the environment, in units of `unit`/`units`.
pub async fn provision_capacity_resource(
    client: &impl RegistryServiceClient,
    env_id: &uuid::Uuid,
    name: &str,
    capacity: u64,
    enforcement_action: EnforcementAction,
) -> anyhow::Result<ResourceDefinition> {
    Ok(client
        .create_resource(
            env_id,
            &ResourceDefinitionCreation {
                name: ResourceName(name.to_string()),
                limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: capacity }),
                enforcement_action,
                unit: "unit".to_string(),
                units: "units".to_string(),
            },
        )
        .await?)
}

/// Creates the rate resource `name` in the environment, in units of `request`/`requests`.
pub async fn provision_rate_resource(
    client: &impl RegistryServiceClient,
    env_id: &uuid::Uuid,
    name: &str,
    rate: u64,
    max_burst: u64,
    period: TimePeriod,
    enforcement_action: EnforcementAction,
) -> anyhow::Result<ResourceDefinition> {
    Ok(client
        .create_resource(
            env_id,
            &ResourceDefinitionCreation {
                name: ResourceName(name.to_string()),
                limit: ResourceLimit::Rate(ResourceRateLimit {
                    value: rate,
                    period,
                    max: max_burst,
                }),
                enforcement_action,
                unit: "request".to_string(),
                units: "requests".to_string(),
            },
        )
        .await?)
}
