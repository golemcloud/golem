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

use super::golem_config::ComponentCacheConfig;
use crate::metrics::component::record_compilation_time;
use crate::services::compilation_limiter::CompilationLimiter;
use async_trait::async_trait;
use futures::StreamExt;
use golem_common::SafeDisplay;
use golem_common::cache::SimpleCache;
use golem_common::cache::{BackgroundEvictionMode, Cache, FullCacheEvictionMode};
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::diff::Hash;
use golem_common::model::environment::EnvironmentId;
use golem_common::tracing::TraceOrigin;
use golem_service_base::clients::registry::{RegistryService, RegistryServiceError};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use golem_service_base::service::compiled_component::CompiledComponentService;
use golem_service_base::service::compiled_component::CompiledComponentServiceConfig;
use golem_service_base::service::type_id_resolution::InvalidationGenerations;
use golem_service_base::storage::blob::BlobStorage;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::task::spawn_blocking;
use tracing::{Instrument, debug, info_span, warn};
use wasmtime::Engine;

/// Service for downloading a specific Golem component from the Golem Component API
#[async_trait]
pub trait ComponentService: Send + Sync {
    async fn get(
        &self,
        engine: &Engine,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError>;

    // If a version is provided, deleted components will also be returned.
    // If no version is provided, only the current deployed non-deleted version is returned.
    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError>;

    /// Resolve a component given a user-provided string. The syntax of the provided string is allowed to vary between implementations.
    /// Resolving component is the component in whose context the resolution is being performed
    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: EnvironmentId,
        resolving_application: ApplicationId,
        resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError>;

    /// Returns all the component metadata the implementation has cached.
    /// This is useful for some mock/local implementations.
    async fn all_cached_metadata(&self) -> Vec<Component>;

    /// Invalidates cached "current deployed" component metadata.
    async fn invalidate_current_deployed_metadata(&self) {}

    /// Invalidates cached "current deployed" component metadata for a specific environment.
    async fn invalidate_current_deployed_metadata_for_environment(
        &self,
        _environment_id: EnvironmentId,
    ) {
        self.invalidate_current_deployed_metadata().await
    }

    /// Invalidates all cached component metadata (both current-deployed and version-pinned)
    /// for a specific environment.
    async fn invalidate_all_metadata_for_environment(&self, environment_id: EnvironmentId);

    /// Invalidates all cached component metadata.
    async fn invalidate_all(&self) {
        self.invalidate_current_deployed_metadata().await
    }
}

pub fn configured(
    cache_config: &ComponentCacheConfig,
    compiled_config: &CompiledComponentServiceConfig,
    registry_service: Arc<dyn RegistryService>,
    blob_storage: Arc<dyn BlobStorage>,
) -> Arc<dyn ComponentService> {
    let compiled_component_service =
        golem_service_base::service::compiled_component::configured(compiled_config, blob_storage);

    Arc::new(ComponentServiceDefault::new(
        registry_service,
        cache_config.max_capacity,
        cache_config.max_metadata_capacity,
        cache_config.time_to_idle,
        cache_config.max_concurrent_compilations,
        compiled_component_service,
    ))
}

#[derive(Clone)]
pub struct ComponentServiceDefault {
    component_cache: LoadedComponentCache,
    component_metadata_cache: Cache<ComponentKey, (), FetchedMetadata, WorkerExecutorError>,
    current_component_metadata_cache:
        Cache<ComponentId, (), FetchedCurrentMetadata, WorkerExecutorError>,
    current_metadata_generations: Arc<InvalidationGenerations<EnvironmentId>>,
    revision_metadata_generations: Arc<InvalidationGenerations<EnvironmentId>>,
    compiled_component_service: Arc<dyn CompiledComponentService>,
    registry_client: Arc<dyn RegistryService>,
    compilation_limiter: CompilationLimiter,
}

/// The metadata of one revision, with the generation of `revision_metadata_generations` recorded
/// before the registry call that fetched it. An invalidation of all metadata of its environment
/// after that point makes it stale. A deployment does not.
#[derive(Clone)]
struct FetchedMetadata {
    generation: u64,
    metadata: Component,
}

/// The metadata of the deployed revision. `generation` is of `current_metadata_generations` and
/// `revision_generation` is of `revision_metadata_generations`, both recorded before the registry
/// call that fetched it.
#[derive(Clone)]
struct FetchedCurrentMetadata {
    generation: u64,
    revision_generation: u64,
    metadata: Component,
}

impl ComponentServiceDefault {
    pub fn new(
        registry_client: Arc<dyn RegistryService>,
        max_component_capacity: usize,
        max_metadata_capacity: usize,
        time_to_idle: Duration,
        max_concurrent_compilations: usize,
        compiled_component_service: Arc<dyn CompiledComponentService>,
    ) -> Self {
        Self {
            registry_client,
            component_cache: create_component_cache(max_component_capacity, time_to_idle),
            component_metadata_cache: create_component_metadata_cache(
                max_metadata_capacity,
                time_to_idle,
            ),
            current_component_metadata_cache: create_current_component_metadata_cache(
                max_metadata_capacity,
                time_to_idle,
            ),
            current_metadata_generations: Arc::default(),
            revision_metadata_generations: Arc::default(),
            compiled_component_service,
            compilation_limiter: CompilationLimiter::new(max_concurrent_compilations),
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for ComponentServiceDefault {
    async fn get(
        &self,
        engine: &Engine,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        let metadata = self
            .get_metadata(component_id, Some(component_revision))
            .await?;
        let wasm_hash = metadata.wasm_hash;
        let key = LoadedComponentKey(wasm_hash, engine.clone());
        let revision_key = ComponentKey {
            component_id,
            component_revision,
        };

        let service = self.clone();
        let load_engine = engine.clone();
        let load_metadata = metadata.clone();
        let load_revision = revision_key.clone();
        let origin = TraceOrigin::capture_current();
        let result = self
            .component_cache
            .get_or_insert_simple_spawned(&key, move || {
                let span = golem_common::related_span!(origin, tracing::Level::INFO, "Load shared component", %wasm_hash);
                async move {
                    service
                        .load_component(&load_engine, &load_metadata)
                        .await
                        .map_err(|error| (load_revision, error))
                }.instrument(span)
            })
            .await;
        let component = match result {
            Ok(component) => component,
            Err((owner, error)) if owner == revision_key => return Err(error),
            // A download failure for another revision must not prevent this one from loading.
            Err(_) => self.load_component(engine, &metadata).await?,
        };
        Ok((component, metadata))
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        match forced_revision {
            Some(component_revision) => {
                let lookups = futures::stream::repeat(ComponentKey {
                    component_id,
                    component_revision,
                })
                .then(|key| self.fresh_revision_metadata(key))
                .filter_map(|lookup| std::future::ready(lookup.transpose()));
                std::pin::pin!(lookups)
                    .next()
                    .await
                    .expect("a repeated lookup does not end")
            }
            None => loop {
                let client = self.registry_client.clone();
                let generations = self.current_metadata_generations.clone();
                let revision_generations = self.revision_metadata_generations.clone();
                let fetched = self
                    .current_component_metadata_cache
                    .get_or_insert_simple_spawned(&component_id, move || async move {
                        let generation = generations.current();
                        let revision_generation = revision_generations.current();
                        let metadata = client
                            .get_deployed_component_metadata(component_id)
                            .await
                            .map_err(|error| {
                            registry_error(RegistryCall::Metadata, component_id, None, error)
                        })?;
                        Ok(FetchedCurrentMetadata {
                            generation,
                            revision_generation,
                            metadata,
                        })
                    })
                    .await?;

                if self
                    .current_metadata_generations
                    .is_current(fetched.metadata.environment_id, fetched.generation)
                {
                    self.component_metadata_cache
                        .get_or_insert_simple(
                            &ComponentKey {
                                component_id,
                                component_revision: fetched.metadata.revision,
                            },
                            || {
                                let fetched = FetchedMetadata {
                                    generation: fetched.revision_generation,
                                    metadata: fetched.metadata.clone(),
                                };
                                Box::pin(async move { Ok(fetched) })
                            },
                        )
                        .await?;

                    // Invalidation can run while the revision-keyed cache is populated.
                    if self
                        .current_metadata_generations
                        .is_current(fetched.metadata.environment_id, fetched.generation)
                    {
                        return Ok(fetched.metadata);
                    }
                }
                self.current_component_metadata_cache
                    .remove_if_cached(&component_id, |cached| {
                        cached.generation == fetched.generation
                    })
                    .await;
            },
        }
    }

    async fn resolve_component(
        &self,
        component_slug: String,
        resolving_environment: EnvironmentId,
        resolving_application: ApplicationId,
        resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        let result = self
            .registry_client
            .resolve_component(
                resolving_account,
                resolving_application,
                resolving_environment,
                &component_slug,
            )
            .await;

        match result {
            Ok(component) => Ok(Some(component.id)),
            Err(RegistryServiceError::NotFound(_)) => Ok(None),
            Err(other) => Err(WorkerExecutorError::runtime(format!(
                "Resolving component failed: {}",
                other.to_safe_string()
            ))),
        }
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        self.component_metadata_cache
            .iter()
            .await
            .into_iter()
            .map(|(_, fetched)| fetched.metadata)
            .collect()
    }

    async fn invalidate_current_deployed_metadata(&self) {
        let generation = self.current_metadata_generations.invalidate_all();
        for (key, _) in self.current_component_metadata_cache.iter().await {
            self.current_component_metadata_cache
                .remove_if_cached(&key, |cached| cached.generation < generation)
                .await;
        }
    }

    async fn invalidate_current_deployed_metadata_for_environment(
        &self,
        environment_id: EnvironmentId,
    ) {
        let generation = self.current_metadata_generations.invalidate(environment_id);
        for (key, fetched) in self.current_component_metadata_cache.iter().await {
            if fetched.metadata.environment_id == environment_id {
                self.current_component_metadata_cache
                    .remove_if_cached(&key, |cached| {
                        cached.metadata.environment_id == environment_id
                            && cached.generation < generation
                    })
                    .await;
            }
        }
    }

    async fn invalidate_all_metadata_for_environment(&self, environment_id: EnvironmentId) {
        self.invalidate_current_deployed_metadata_for_environment(environment_id)
            .await;
        self.revision_metadata_generations
            .invalidate(environment_id);

        let keys = self
            .component_metadata_cache
            .iter()
            .await
            .into_iter()
            .filter_map(|(key, fetched)| {
                (fetched.metadata.environment_id == environment_id).then_some(key)
            })
            .collect::<Vec<_>>();

        for key in keys {
            self.component_metadata_cache.remove(&key).await;
        }
    }

    async fn invalidate_all(&self) {
        self.invalidate_current_deployed_metadata().await;
        self.revision_metadata_generations.invalidate_all();

        let metadata_keys = self.component_metadata_cache.keys().await;
        for key in metadata_keys {
            self.component_metadata_cache.remove(&key).await;
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ComponentKey {
    component_id: ComponentId,
    component_revision: ComponentRevision,
}

impl ComponentServiceDefault {
    /// Looks up the metadata of one revision through the cache. The answer of a lookup that was in
    /// flight during an invalidation of all metadata of its environment is not kept. An example
    /// is a deletion of the environment. Such an answer is removed from the cache, and the result
    /// is `None`.
    async fn fresh_revision_metadata(
        &self,
        key: ComponentKey,
    ) -> Result<Option<Component>, WorkerExecutorError> {
        let ComponentKey {
            component_id,
            component_revision,
        } = key.clone();
        let client = self.registry_client.clone();
        let generations = self.revision_metadata_generations.clone();
        let fetched = self
            .component_metadata_cache
            .get_or_insert_simple(&key, || {
                Box::pin(async move {
                    let generation = generations.current();
                    let metadata = client
                        .get_component_metadata(component_id, component_revision)
                        .await
                        .map_err(|error| {
                            registry_error(
                                RegistryCall::Metadata,
                                component_id,
                                Some(component_revision),
                                error,
                            )
                        })?;
                    Ok(FetchedMetadata {
                        generation,
                        metadata,
                    })
                })
            })
            .await?;
        if self
            .revision_metadata_generations
            .is_current(fetched.metadata.environment_id, fetched.generation)
        {
            return Ok(Some(fetched.metadata));
        }
        self.component_metadata_cache
            .remove_if_cached(&key, |cached| cached.generation == fetched.generation)
            .await;
        Ok(None)
    }

    async fn load_component(
        &self,
        engine: &Engine,
        metadata: &Component,
    ) -> Result<wasmtime::component::Component, WorkerExecutorError> {
        let Component {
            id: component_id,
            revision: component_revision,
            wasm_hash,
            ..
        } = *metadata;
        match self
            .compiled_component_service
            .get(wasm_hash, component_id, component_revision, engine)
            .await
        {
            Ok(Some(component)) => return Ok(component),
            Ok(None) => (),
            Err(error) => {
                warn!(%component_id, %component_revision, %error, "Failed to download compiled component")
            }
        }

        // Bound the local compile fallback working set when both caches miss.
        self.compilation_limiter.run(async {
            let bytes = self.registry_client.download_component(component_id, component_revision).await
                .map_err(|error| registry_error(RegistryCall::DownloadComponent, component_id, Some(component_revision), error))?;
            let start = Instant::now();
            let span = info_span!("Loading WASM component");
            let engine = engine.clone();
            let component = spawn_blocking(move || {
                let _enter = span.enter();
                if blake3::hash(&bytes) != *wasm_hash.as_blake3_hash() {
                    return Err(WorkerExecutorError::component_download_failed(component_id, component_revision, "Wasm hash mismatch".to_string()));
                }
                wasmtime::component::Component::from_binary(&engine, &bytes)
                    .map_err(|error| WorkerExecutorError::ComponentParseFailed { component_id, component_revision, reason: error.to_string() })
            }).await.map_err(compilation_join_error)??;
            let compilation_time = start.elapsed();
            record_compilation_time(compilation_time);
            debug!(%component_id, compilation_time_ms = compilation_time.as_millis(), "Compiled component");

            if let Err(error) = self.compiled_component_service.put(wasm_hash, component_id, component_revision, &component).await {
                warn!(%component_id, %component_revision, %error, "Failed to upload compiled component");
            }
            Ok(component)
        }).await
    }
}

// Loaded components belong to an engine instance, not just a compatible engine configuration.
#[derive(Clone, Debug)]
struct LoadedComponentKey(Hash, Engine);

type LoadedComponentCache = Cache<
    LoadedComponentKey,
    (),
    wasmtime::component::Component,
    (ComponentKey, WorkerExecutorError),
>;

impl PartialEq for LoadedComponentKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 && Engine::same(&self.1, &other.1)
    }
}

impl Eq for LoadedComponentKey {}

impl std::hash::Hash for LoadedComponentKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0, state);
    }
}

fn create_component_metadata_cache(
    max_capacity: usize,
    time_to_idle: Duration,
) -> Cache<ComponentKey, (), FetchedMetadata, WorkerExecutorError> {
    Cache::new(
        Some(max_capacity),
        FullCacheEvictionMode::LeastRecentlyUsed(1),
        BackgroundEvictionMode::OlderThan {
            ttl: time_to_idle,
            period: Duration::from_secs(60),
        },
        "component_metadata",
    )
}

fn create_current_component_metadata_cache(
    max_capacity: usize,
    time_to_idle: Duration,
) -> Cache<ComponentId, (), FetchedCurrentMetadata, WorkerExecutorError> {
    Cache::new(
        Some(max_capacity),
        FullCacheEvictionMode::LeastRecentlyUsed(1),
        BackgroundEvictionMode::OlderThan {
            ttl: time_to_idle,
            period: Duration::from_secs(60),
        },
        "current_component_metadata",
    )
}

fn create_component_cache(max_capacity: usize, time_to_idle: Duration) -> LoadedComponentCache {
    Cache::new(
        Some(max_capacity),
        FullCacheEvictionMode::LeastRecentlyUsed(1),
        BackgroundEvictionMode::OlderThan {
            ttl: time_to_idle,
            period: Duration::from_secs(60),
        },
        "component",
    )
}

/// The call to the component service that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistryCall {
    /// The metadata of a component revision.
    Metadata,
    /// The binary of a component revision.
    DownloadComponent,
}

/// Metadata-detectable restrictions checked before reserving memory or loading a target.
/// Wasmtime still validates features that are not represented in component metadata.
pub(crate) fn component_support_error(metadata: &ComponentMetadata) -> Option<&'static str> {
    if metadata.has_shared_linear_memory() {
        Some("The target revision uses WebAssembly threads, which Golem does not support")
    } else {
        None
    }
}

/// Whether a lookup of a component revision found no component. The registry finds no component
/// of a deleted environment, application or account.
pub(crate) fn revision_is_not_found(lookup: &Result<Component, WorkerExecutorError>) -> bool {
    matches!(lookup, Err(WorkerExecutorError::ComponentNotFound { .. }))
}

pub(crate) fn compilation_join_error(error: tokio::task::JoinError) -> WorkerExecutorError {
    if error.is_cancelled() {
        WorkerExecutorError::Interrupted {
            kind: golem_common::model::InterruptKind::Restart,
        }
    } else {
        WorkerExecutorError::runtime(format!("Component compilation task failed: {error}"))
    }
}

/// The executor error of a failed component service call. It keeps the kind of the failure: the
/// service did not answer (`ComponentServiceUnavailable`, a later call can succeed), the revision
/// does not exist (`ComponentNotFound`), or the service refused the call
/// (`ComponentServiceRefused`). A revision without a binary is a refusal of the download.
fn registry_error(
    call: RegistryCall,
    component_id: ComponentId,
    component_revision: Option<ComponentRevision>,
    error: RegistryServiceError,
) -> WorkerExecutorError {
    use golem_service_base::error::worker_executor::ComponentServiceRefusal;
    let refused = |kind| WorkerExecutorError::ComponentServiceRefused {
        component_id,
        component_revision,
        kind,
        reason: error.to_safe_string(),
    };
    match (&error, call) {
        (
            RegistryServiceError::InternalClientError(_)
            | RegistryServiceError::InternalServerError(_),
            _,
        ) => WorkerExecutorError::ComponentServiceUnavailable {
            component_id,
            component_revision,
            reason: error.to_safe_string(),
        },
        (RegistryServiceError::NotFound(_), RegistryCall::Metadata) => {
            WorkerExecutorError::ComponentNotFound { component_id }
        }
        (RegistryServiceError::NotFound(_), RegistryCall::DownloadComponent) => {
            refused(ComponentServiceRefusal::MissingBinary)
        }
        (RegistryServiceError::Unauthorized(_), _) => {
            refused(ComponentServiceRefusal::Unauthorized)
        }
        (RegistryServiceError::CouldNotAuthenticate(_), _) => {
            refused(ComponentServiceRefusal::CouldNotAuthenticate)
        }
        (RegistryServiceError::BadRequest(_), _) => refused(ComponentServiceRefusal::BadRequest),
        (RegistryServiceError::LimitExceeded(_), _) => {
            refused(ComponentServiceRefusal::LimitExceeded)
        }
        (
            RegistryServiceError::AlreadyExists(_) | RegistryServiceError::RuntimeCardRevoked(_),
            _,
        ) => refused(ComponentServiceRefusal::Other),
    }
}

#[cfg(test)]
mod tests;
