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

use async_trait::async_trait;
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use golem_worker_executor::services::component::ComponentService;
use std::cmp::Reverse;
use std::sync::{Arc, Mutex};
use wasmtime::Engine;

#[derive(Clone, Debug)]
pub(super) enum TypeResolutionLookup {
    Metadata(ComponentId, Option<ComponentRevision>),
    Discovery,
}

/// Gives local type discovery the newest revision first, so a deployment change is observable
/// rather than depending on the local component cache's HashMap iteration order.
pub(super) struct TypeResolutionComponents {
    pub inner: Arc<dyn ComponentService>,
    pub lookups: Arc<Mutex<Vec<TypeResolutionLookup>>>,
}

#[async_trait]
impl ComponentService for TypeResolutionComponents {
    async fn get(
        &self,
        engine: &Engine,
        component_id: ComponentId,
        revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        self.inner.get(engine, component_id, revision).await
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        self.lookups
            .lock()
            .unwrap()
            .push(TypeResolutionLookup::Metadata(component_id, revision));
        self.inner.get_metadata(component_id, revision).await
    }

    async fn resolve_component(
        &self,
        reference: String,
        environment: EnvironmentId,
        application: ApplicationId,
        account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(reference, environment, application, account)
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        self.lookups
            .lock()
            .unwrap()
            .push(TypeResolutionLookup::Discovery);
        let mut metadata = self.inner.all_cached_metadata().await;
        metadata.sort_by_key(|component| Reverse(component.revision));
        metadata
    }

    async fn invalidate_all_metadata_for_environment(&self, environment: EnvironmentId) {
        self.inner
            .invalidate_all_metadata_for_environment(environment)
            .await;
    }
}
