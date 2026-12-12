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
//! A component service outage: the faults and gates a test puts on the executor's component
//! service, and the fetches it observed.

use async_trait::async_trait;
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::component_metadata::{ComponentMetadata, LinearMemory};
use golem_common::model::environment::EnvironmentId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use golem_worker_executor::services::component::ComponentService;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

use crate::TestExecutorOverrides;

impl TestExecutorOverrides {
    /// Wraps the executor's component service so that `outage` decides its faults.
    pub fn with_component_service_outage(self, outage: &Arc<ComponentServiceOutage>) -> Self {
        assert!(
            self.wrap_component_service.is_none(),
            "the overrides already wrap the component service"
        );
        let outage = outage.clone();
        Self {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: outage.clone(),
                })
            })),
            ..self
        }
    }
}

/// The two ends of a fetch gate: `entered` resolves when the held fetch reaches the gate, and
/// sending on `release` lets it continue.
pub struct FetchGate {
    pub entered: oneshot::Receiver<()>,
    pub release: oneshot::Sender<()>,
}

/// The component service of the executor, with the faults of a [`ComponentServiceOutage`].
struct FlakyComponentService {
    inner: Arc<dyn ComponentService>,
    outage: Arc<ComponentServiceOutage>,
}

struct ComponentFetchGate {
    revision: ComponentRevision,
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// The revision that the executor's component service cannot give, whether it is down, and how many
/// fetches it refused. A revision whose metadata is lost gives its component, and after that no
/// metadata, as if the revision were deleted between the two fetches. A revision whose metadata
/// is unavailable gives its component, and after that no metadata while the service is down.
#[derive(Default)]
pub struct ComponentServiceOutage {
    revision: Mutex<Option<ComponentRevision>>,
    down: AtomicBool,
    refused: AtomicUsize,
    get_failure: Mutex<Option<(ComponentRevision, WorkerExecutorError)>>,
    target_gets: AtomicUsize,
    gets: Mutex<HashMap<ComponentRevision, usize>>,
    shared_metadata: Mutex<Vec<(ComponentRevision, Vec<LinearMemory>)>>,
    metadata_lost: Mutex<Option<ComponentRevision>>,
    metadata_unavailable: Mutex<Option<ComponentRevision>>,
    fetched: AtomicBool,
    metadata_gate: Mutex<Option<ComponentFetchGate>>,
    component_gate: Mutex<Option<ComponentFetchGate>>,
    metadata_fetches: Mutex<Vec<ComponentRevision>>,
    cached_metadata_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    cached_metadata_fetches: AtomicUsize,
    resolutions: AtomicUsize,
}

impl ComponentServiceOutage {
    /// Holds the next enumeration of cached component metadata.
    pub fn gate_cached_metadata(&self) -> FetchGate {
        let (entered, receipt) = oneshot::channel();
        let (release, released) = oneshot::channel();
        assert!(
            self.cached_metadata_gate
                .lock()
                .unwrap()
                .replace((entered, released))
                .is_none()
        );
        FetchGate {
            entered: receipt,
            release,
        }
    }

    pub fn cached_metadata_fetches(&self) -> usize {
        self.cached_metadata_fetches.load(Ordering::SeqCst)
    }

    /// The number of component references the service has resolved.
    pub fn resolutions(&self) -> usize {
        self.resolutions.load(Ordering::SeqCst)
    }

    /// Holds the next fetch of the component of `revision` until the gate is released.
    pub fn gate_component(&self, revision: ComponentRevision) -> FetchGate {
        let (entered, receipt) = oneshot::channel();
        let (release, released) = oneshot::channel();
        assert!(
            self.component_gate
                .lock()
                .unwrap()
                .replace(ComponentFetchGate {
                    revision,
                    entered,
                    release: released,
                })
                .is_none()
        );
        FetchGate {
            entered: receipt,
            release,
        }
    }

    /// Holds the next fetch of the metadata of `revision` until the gate is released.
    pub fn gate_metadata(&self, revision: ComponentRevision) -> FetchGate {
        let (entered, receipt) = oneshot::channel();
        let (release, released) = oneshot::channel();
        assert!(
            self.metadata_gate
                .lock()
                .unwrap()
                .replace(ComponentFetchGate {
                    revision,
                    entered,
                    release: released,
                })
                .is_none()
        );
        FetchGate {
            entered: receipt,
            release,
        }
    }

    /// The revisions of the forced metadata fetches, in order.
    pub fn metadata_fetches(&self) -> Vec<ComponentRevision> {
        self.metadata_fetches.lock().unwrap().clone()
    }

    /// Takes the service down for `revision`: its fetches fail as unavailable until
    /// [`ComponentServiceOutage::end`].
    pub fn begin(&self, revision: ComponentRevision) {
        *self.revision.lock().unwrap() = Some(revision);
        self.down.store(true, Ordering::SeqCst);
    }

    /// Brings the service back up.
    pub fn end(&self) {
        self.down.store(false, Ordering::SeqCst);
    }

    /// The number of fetches the outage refused.
    pub fn refused(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }

    /// Makes the metadata of `revision` not found once its component was fetched.
    pub fn lose_metadata_after_get(&self, revision: ComponentRevision) {
        *self.metadata_lost.lock().unwrap() = Some(revision);
    }

    /// Takes the service down, and makes the metadata of `revision` unavailable once its
    /// component was fetched.
    pub fn make_metadata_unavailable_after_get(&self, revision: ComponentRevision) {
        *self.metadata_unavailable.lock().unwrap() = Some(revision);
        self.down.store(true, Ordering::SeqCst);
    }

    /// Makes `revision` the affected revision without taking the service down, so its fetches
    /// count in [`ComponentServiceOutage::target_gets`].
    pub fn affect(&self, revision: ComponentRevision) {
        *self.revision.lock().unwrap() = Some(revision);
    }

    /// Fails the next component fetch of `revision` with `error`.
    pub fn fail_next_get(&self, revision: ComponentRevision, error: WorkerExecutorError) {
        *self.get_failure.lock().unwrap() = Some((revision, error));
    }

    /// Gives the metadata of each listed revision these linear memories.
    pub fn set_shared_metadata(&self, memories: Vec<(ComponentRevision, Vec<LinearMemory>)>) {
        *self.shared_metadata.lock().unwrap() = memories;
    }

    /// The number of component fetches of each revision.
    pub fn gets(&self) -> HashMap<ComponentRevision, usize> {
        self.gets.lock().unwrap().clone()
    }

    /// The number of component fetches of the affected revision.
    pub fn target_gets(&self) -> usize {
        self.target_gets.load(Ordering::SeqCst)
    }

    fn got(&self, revision: ComponentRevision) {
        if *self.metadata_lost.lock().unwrap() == Some(revision)
            || *self.metadata_unavailable.lock().unwrap() == Some(revision)
        {
            self.fetched.store(true, Ordering::SeqCst);
        }
    }

    /// Fails a fetch of the metadata of the revision after its component was fetched.
    fn check_metadata(
        &self,
        component_id: ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<(), WorkerExecutorError> {
        let lost = revision.is_some()
            && *self.metadata_lost.lock().unwrap() == revision
            && self.fetched.load(Ordering::SeqCst);
        let unavailable = revision.is_some()
            && *self.metadata_unavailable.lock().unwrap() == revision
            && self.fetched.load(Ordering::SeqCst)
            && self.down.load(Ordering::SeqCst);
        if lost {
            self.refused.fetch_add(1, Ordering::SeqCst);
            Err(WorkerExecutorError::ComponentNotFound { component_id })
        } else if unavailable {
            self.refused.fetch_add(1, Ordering::SeqCst);
            Err(WorkerExecutorError::ComponentServiceUnavailable {
                component_id,
                component_revision: revision,
                reason: "the component service is down".to_string(),
            })
        } else {
            self.check(component_id, revision)
        }
    }

    /// Fails a fetch of the revision while the service is down.
    fn check(
        &self,
        component_id: ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<(), WorkerExecutorError> {
        let affected = revision.is_some() && *self.revision.lock().unwrap() == revision;
        if affected && self.down.load(Ordering::SeqCst) {
            self.refused.fetch_add(1, Ordering::SeqCst);
            Err(WorkerExecutorError::ComponentServiceUnavailable {
                component_id,
                component_revision: revision,
                reason: "the component service is down".to_string(),
            })
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl ComponentService for FlakyComponentService {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        let gate = {
            let mut gate = self.outage.component_gate.lock().unwrap();
            if gate
                .as_ref()
                .is_some_and(|gate| gate.revision == component_revision)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            gate.release
                .await
                .map_err(|_| WorkerExecutorError::runtime("component gate dropped"))?;
        }
        *self
            .outage
            .gets
            .lock()
            .unwrap()
            .entry(component_revision)
            .or_default() += 1;
        if *self.outage.revision.lock().unwrap() == Some(component_revision) {
            self.outage.target_gets.fetch_add(1, Ordering::SeqCst);
        }
        {
            let mut failure = self.outage.get_failure.lock().unwrap();
            if failure
                .as_ref()
                .is_some_and(|(revision, _)| *revision == component_revision)
            {
                let (_, error) = failure.take().unwrap();
                self.outage.refused.fetch_add(1, Ordering::SeqCst);
                return Err(error);
            }
        }
        self.outage.check(component_id, Some(component_revision))?;
        let result = self
            .inner
            .get(engine, component_id, component_revision)
            .await?;
        self.outage.got(component_revision);
        Ok(result)
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        if let Some(revision) = forced_revision {
            self.outage.metadata_fetches.lock().unwrap().push(revision);
        }
        let gate = {
            let mut gate = self.outage.metadata_gate.lock().unwrap();
            if gate
                .as_ref()
                .is_some_and(|gate| Some(gate.revision) == forced_revision)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            gate.release
                .await
                .map_err(|_| WorkerExecutorError::runtime("metadata gate dropped"))?;
        }
        self.outage.check_metadata(component_id, forced_revision)?;
        let mut component = self
            .inner
            .get_metadata(component_id, forced_revision)
            .await?;
        if let Some((_, memories)) = self
            .outage
            .shared_metadata
            .lock()
            .unwrap()
            .iter()
            .find(|(revision, _)| component.revision == *revision)
        {
            let metadata = &component.metadata;
            component.metadata = ComponentMetadata::from_parts(
                metadata.known_exports().clone(),
                memories.clone(),
                metadata.agent_types().to_vec(),
                metadata.agent_type_provision_configs().clone(),
            )
            .with_component_provision_config(metadata.component_provision_config().clone());
        }
        Ok(component)
    }

    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: EnvironmentId,
        resolving_application: ApplicationId,
        resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        self.outage.resolutions.fetch_add(1, Ordering::SeqCst);
        self.inner
            .resolve_component(
                component_reference,
                resolving_environment,
                resolving_application,
                resolving_account,
            )
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        self.outage
            .cached_metadata_fetches
            .fetch_add(1, Ordering::SeqCst);
        let gate = self.outage.cached_metadata_gate.lock().unwrap().take();
        if let Some((entered, released)) = gate {
            let _ = entered.send(());
            let _ = released.await;
        }
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_current_deployed_metadata(&self) {
        self.inner.invalidate_current_deployed_metadata().await;
    }

    async fn invalidate_current_deployed_metadata_for_environment(
        &self,
        environment_id: EnvironmentId,
    ) {
        self.inner
            .invalidate_current_deployed_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all_metadata_for_environment(&self, environment_id: EnvironmentId) {
        self.inner
            .invalidate_all_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all(&self) {
        self.inner.invalidate_all().await;
    }
}
