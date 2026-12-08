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

use anyhow::{Context, anyhow};
use golem_common::base_model::component_metadata::{
    AgentTypeProvisionConfig, ComponentProvisionConfig, ConfigBinding, KnownExports,
};
use golem_common::cache::{BackgroundEvictionMode, Cache, FullCacheEvictionMode, SimpleCache};
use golem_common::model::account::AccountEmail;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::extraction::extract_component_metadata;
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::component::{ComponentDto, ComponentId, ComponentName, ComponentRevision};
use golem_common::model::component_metadata::OplogProcessorConfigDeclaration;
use golem_common::model::component_metadata::{
    ComponentMetadata, LinearMemory, RawComponentMetadata,
};
use golem_common::model::diff::{Hash, Hashable};
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::schema::agent::AgentTypeSchema;
use golem_service_base::model::component::Component;
use golem_test_framework::dsl::default_test_agent_initial_permissions_for_account;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::{debug, info};
use uuid::Uuid;

const WASMS_DIRNAME: &str = "wasms";

#[derive(Clone)]
pub(crate) struct CachedAnalysis {
    pub(crate) memories: Vec<LinearMemory>,
    pub(crate) known_exports: KnownExports,
    pub(crate) agent_types: Vec<AgentTypeSchema>,
    pub(crate) oplog_processor_config: Option<OplogProcessorConfigDeclaration>,
    pub(crate) wasm_hash: Hash,
}

pub struct FileSystemComponentWriter {
    root: PathBuf,
    analysis_cache: Cache<blake3::Hash, (), CachedAnalysis, String>,
    component_cache: Cache<(ComponentId, ComponentRevision), (), Component, String>,
    latest_revisions: Mutex<HashMap<ComponentId, ComponentRevision>>,
}

impl FileSystemComponentWriter {
    pub async fn new(root: &Path) -> Self {
        info!("Using a directory for storing components: {root:?}");

        // If we keep metadata around for multiple runs invariants like unique name
        // might be violated.
        // Ignore the error as this will fail if the directory does not exist.
        let _ = tokio::fs::remove_dir_all(root).await;

        Self {
            root: root.to_path_buf(),
            analysis_cache: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "component_analysis",
            ),
            component_cache: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "component_metadata",
            ),
            latest_revisions: Mutex::new(HashMap::new()),
        }
    }

    /// Attaches to an existing component store directory without clearing it.
    ///
    /// Use this from worker subprocesses (Phase 3.4) when the parent already
    /// owns the on-disk component store. Unlike [`Self::new`], this
    /// constructor does **not** call `remove_dir_all` on `root`, so the
    /// parent's already-written components survive worker startup.
    ///
    /// The in-memory caches (`analysis_cache`, `component_cache`,
    /// `latest_revisions`) start empty in each worker; they are populated
    /// on-demand by `get_or_insert_simple` and the on-disk scan fallback in
    /// [`Self::get_latest_revision`].
    pub fn attach_existing(root: &Path) -> Self {
        // Fail fast if the parent-prepared directory does not exist or
        // cannot be canonicalized: without this, a later worker write
        // would silently create a fresh directory at the descriptor path
        // instead of attaching to the parent's already-warmed store,
        // re-introducing per-worker component caches (the exact regression
        // Phase 3.4 set out to avoid).
        let root = std::fs::canonicalize(root).unwrap_or_else(|e| {
            panic!(
                "FileSystemComponentWriter::attach_existing: {root:?} \
                 must already exist (worker-side attach to parent-prepared \
                 component store): {e}"
            )
        });

        info!("Attaching to existing component store directory: {root:?}");

        Self {
            root,
            analysis_cache: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "component_analysis",
            ),
            component_cache: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "component_metadata",
            ),
            latest_revisions: Mutex::new(HashMap::new()),
        }
    }

    async fn write_component_to_filesystem(
        &self,
        source_path: &Path,
        component_name: &str,
        component_id: &ComponentId,
        component_revision: ComponentRevision,
        agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
        skip_analysis: bool,
        environment_id: EnvironmentId,
        application_id: ApplicationId,
        account_id: AccountId,
        original_source_hash: Option<blake3::Hash>,
    ) -> anyhow::Result<Component> {
        let target_dir = &self.root;

        debug!("Local component store: {target_dir:?}");
        {
            let wasm_dir = target_dir.join(WASMS_DIRNAME);
            if !wasm_dir.exists() {
                tokio::fs::create_dir_all(wasm_dir)
                    .await
                    .map_err(|err| anyhow!("Failed to create component store directory: {err}"))?;
            }
        }

        if !source_path.exists() {
            return Err(anyhow!("Source file does not exist: {source_path:?}"));
        }

        let wasm_filename = format!("{WASMS_DIRNAME}/{component_id}-{component_revision}.wasm");
        let target_path = target_dir.join(&wasm_filename);

        let CachedAnalysis {
            memories,
            known_exports,
            agent_types,
            oplog_processor_config,
            wasm_hash,
        } = {
            if skip_analysis {
                let content = tokio::fs::read(source_path).await?;
                let blake3_hash = blake3::hash(&content);
                let wasm_hash = Hash::from(blake3_hash);

                CachedAnalysis {
                    memories: vec![],
                    known_exports: KnownExports::default(),
                    agent_types: vec![],
                    oplog_processor_config: None,
                    wasm_hash,
                }
            } else {
                self.analyze_component(source_path, original_source_hash)
                    .await?
            }
        };

        tokio::fs::copy(source_path, &target_path)
            .await
            .map_err(|err| anyhow!("Failed to copy WASM to the local component store: {err:#}"))?;

        let size = tokio::fs::metadata(&target_path)
            .await
            .map_err(|err| anyhow!("Failed to read component size: {err:#}"))?
            .len();

        let agent_type_provision_configs =
            with_default_agent_provision_configs(agent_type_provision_configs, &agent_types)?;

        let metadata = LocalFileSystemComponentMetadata {
            account_id,
            environment_id,
            application_id,
            component_id: *component_id,
            component_name: component_name.to_string(),
            revision: component_revision,
            agent_type_provision_configs,
            component_provision_config: ComponentProvisionConfig::default(),
            size,
            memories,
            known_exports,
            wasm_filename,
            agent_types,
            oplog_processor_config,
            target_path,
            wasm_hash,
            final_hash: Hash::empty(),
        }
        .with_updated_hash()?;

        write_metadata_to_file(
            &metadata,
            &target_dir.join(metadata_filename(component_id, component_revision)),
        )
        .await?;

        self.latest_revisions
            .lock()
            .unwrap()
            .entry(*component_id)
            .and_modify(|rev| {
                if component_revision > *rev {
                    *rev = component_revision;
                }
            })
            .or_insert(component_revision);

        tracing::info!(
            "Wrote component {} with revision {} to local component service",
            metadata.component_id,
            metadata.revision
        );

        Ok(metadata.into())
    }

    async fn analyze_memories_and_known_exports(
        path: &Path,
    ) -> anyhow::Result<(Vec<LinearMemory>, KnownExports)> {
        let component_bytes = &tokio::fs::read(path).await?;
        let raw_component_metadata = RawComponentMetadata::analyse_component(component_bytes)?;

        Ok((
            raw_component_metadata.memories,
            raw_component_metadata.known_exports,
        ))
    }

    async fn analyze_component(
        &self,
        source_path: &Path,
        original_source_hash: Option<blake3::Hash>,
    ) -> anyhow::Result<CachedAnalysis> {
        if !source_path.exists() {
            return Err(anyhow!("Source file does not exist: {source_path:?}"));
        }

        let content = tokio::fs::read(source_path).await?;
        let blake3_hash = blake3::hash(&content);
        let analysis_cache_key = original_source_hash.unwrap_or(blake3_hash);
        let wasm_hash = Hash::from(blake3_hash);

        self.analysis_cache
            .get_or_insert_simple(&analysis_cache_key, async || {
                debug!(
                    "Analyzing component {source_path} (hash {blake3_hash})",
                    source_path = source_path.display()
                );

                let (memories, known_exports) =
                    Self::analyze_memories_and_known_exports(source_path)
                        .await
                        .map_err(|err| format!("Failed to analyze component: {err:#}"))?;

                let extracted = extract_component_metadata(source_path, false, true)
                    .await
                    .map_err(|err| format!("Failed analyzing component: {err}"))?;

                Ok(CachedAnalysis {
                    memories,
                    known_exports,
                    agent_types: extracted.agent_types,
                    oplog_processor_config: extracted.oplog_processor_config,
                    wasm_hash,
                })
            })
            .await
            .map_err(|err| anyhow!("{err}"))
    }

    async fn load_metadata(
        &self,
        component_id: &ComponentId,
        component_revision: ComponentRevision,
    ) -> anyhow::Result<LocalFileSystemComponentMetadata> {
        load_metadata_from(&self.root, component_id, component_revision).await
    }

    pub async fn get_or_add_component(
        &self,
        local_path: &Path,
        name: &str,
        agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
        environment_id: EnvironmentId,
        application_id: ApplicationId,
        account_id: AccountId,
        original_source_hash: Option<blake3::Hash>,
    ) -> Component {
        self.add_component(
            local_path,
            name,
            agent_type_provision_configs,
            environment_id,
            application_id,
            account_id,
            original_source_hash,
        )
        .await
        .expect("Failed to add component")
    }

    pub async fn add_component(
        &self,
        local_path: &Path,
        name: &str,
        agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
        environment_id: EnvironmentId,
        application_id: ApplicationId,
        account_id: AccountId,
        original_source_hash: Option<blake3::Hash>,
    ) -> anyhow::Result<Component> {
        self.write_component_to_filesystem(
            local_path,
            name,
            &ComponentId(Uuid::new_v4()),
            ComponentRevision::INITIAL,
            agent_type_provision_configs,
            false,
            environment_id,
            application_id,
            account_id,
            original_source_hash,
        )
        .await
    }

    pub(crate) async fn analyze_component_metadata(
        &self,
        local_path: &Path,
        original_source_hash: Option<blake3::Hash>,
    ) -> anyhow::Result<CachedAnalysis> {
        self.analyze_component(local_path, original_source_hash)
            .await
    }

    pub async fn add_component_with_id(
        &self,
        local_path: &Path,
        component_id: &ComponentId,
        component_name: &str,
        environment_id: EnvironmentId,
        application_id: ApplicationId,
        account_id: AccountId,
    ) -> anyhow::Result<Component> {
        self.write_component_to_filesystem(
            local_path,
            component_name,
            component_id,
            ComponentRevision::INITIAL,
            BTreeMap::new(),
            false,
            environment_id,
            application_id,
            account_id,
            None,
        )
        .await
    }

    pub async fn update_component(
        &self,
        component_id: &ComponentId,
        local_path: Option<&Path>,
        agent_type_provision_configs: Option<BTreeMap<AgentTypeName, AgentTypeProvisionConfig>>,
        original_source_hash: Option<blake3::Hash>,
    ) -> anyhow::Result<Component> {
        let target_dir = &self.root;

        debug!("Local component store: {target_dir:?}");
        if !target_dir.exists() {
            std::fs::create_dir_all(target_dir)
                .expect("Failed to create component store directory");
        }

        let last_revision = self.get_latest_revision(component_id).await;

        let new_revision = last_revision.next().unwrap();

        let old_metadata = self
            .load_metadata(component_id, last_revision)
            .await
            .expect("failed to read metadata");

        let component = self
            .write_component_to_filesystem(
                local_path.unwrap_or(old_metadata.target_path.as_path()),
                &old_metadata.component_name,
                component_id,
                new_revision,
                agent_type_provision_configs.unwrap_or(old_metadata.agent_type_provision_configs),
                false,
                old_metadata.environment_id,
                old_metadata.application_id,
                old_metadata.account_id,
                original_source_hash,
            )
            .await
            .expect("Failed to write component to filesystem");

        Ok(component)
    }

    /// Pre-warms the analysis cache for a given WASM component file.
    /// This performs the expensive `extract_agent_types` and metadata analysis
    /// ahead of time so that subsequent `write_component_to_filesystem` calls
    /// for the same WASM binary hit the cache instead of doing cold compilation.
    #[tracing::instrument(level = "info", skip_all, fields(source_path = %source_path.display()))]
    pub async fn warm_cache(&self, source_path: &Path) -> anyhow::Result<()> {
        info!("Pre-warming analysis cache for {}", source_path.display());
        let start = std::time::Instant::now();

        let content = tokio::fs::read(source_path).await?;
        let blake3_hash = blake3::hash(&content);

        self.analysis_cache
            .get_or_insert_simple(&blake3_hash, async || {
                info!(
                    "Compiling and analyzing {} (hash {blake3_hash})",
                    source_path.display()
                );

                let (memories, known_exports) =
                    Self::analyze_memories_and_known_exports(source_path)
                        .await
                        .map_err(|err| format!("Failed to analyze component: {err:#}"))?;

                let extracted = extract_component_metadata(source_path, false, true)
                    .await
                    .map_err(|err| format!("Failed analyzing component: {err}"))?;

                Ok(CachedAnalysis {
                    memories,
                    known_exports,
                    agent_types: extracted.agent_types,
                    oplog_processor_config: extracted.oplog_processor_config,
                    wasm_hash: blake3_hash.into(),
                })
            })
            .await
            .map_err(|err| anyhow!("{err}"))?;

        let elapsed = start.elapsed();
        info!(
            "Pre-warming complete for {} in {:.2}s",
            source_path.display(),
            elapsed.as_secs_f64()
        );

        Ok(())
    }

    pub async fn get_latest_revision(&self, component_id: &ComponentId) -> ComponentRevision {
        if let Some(rev) = self.latest_revisions.lock().unwrap().get(component_id) {
            return *rev;
        }

        let target_dir = &self.root;

        let component_id_str = component_id.to_string();
        let mut revisions = std::fs::read_dir(target_dir)
            .expect("Failed to read component store directory")
            .filter_map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path();
                let file_name = path.file_name().unwrap().to_str().unwrap();

                if file_name.starts_with(&component_id_str) && file_name.ends_with(".json") {
                    let version_part = file_name.split('-').next_back().unwrap();
                    let version_part = version_part[..version_part.len() - 5].to_string();
                    version_part.parse::<u64>().ok()
                } else {
                    None
                }
            })
            .collect::<Vec<u64>>();
        revisions.sort();
        let rev = ComponentRevision::new(*revisions.last().unwrap_or(&0)).unwrap();
        self.latest_revisions
            .lock()
            .unwrap()
            .insert(*component_id, rev);
        rev
    }

    pub async fn get_latest_component_metadata(
        &self,
        component_id: &ComponentId,
    ) -> anyhow::Result<Component> {
        let revision = self.get_latest_revision(component_id).await;
        self.get_component_metadata_at_revision(component_id, revision)
            .await
    }

    pub async fn set_component_provision_config(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
        config: ComponentProvisionConfig,
    ) -> anyhow::Result<()> {
        let mut metadata = self.load_metadata(component_id, revision).await?;
        metadata.component_provision_config = config;
        let metadata = metadata.with_updated_hash()?;
        write_metadata_to_file(
            &metadata,
            &self.root.join(metadata_filename(component_id, revision)),
        )
        .await?;
        self.component_cache
            .remove(&(*component_id, revision))
            .await;
        Ok(())
    }

    pub async fn get_component_metadata_at_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<Component> {
        let key = (*component_id, revision);
        let root = self.root.clone();
        self.component_cache
            .get_or_insert_simple(&key, async || {
                let metadata = load_metadata_from(&root, &key.0, key.1)
                    .await
                    .map_err(|err| format!("Failed to load component metadata: {err:#}"))?;
                let component: Component = metadata.into();
                Ok(component)
            })
            .await
            .map_err(|err| anyhow!("{err}"))
    }
}

async fn write_metadata_to_file(
    metadata: &LocalFileSystemComponentMetadata,
    path: &Path,
) -> anyhow::Result<()> {
    let json = serde_json::to_string(metadata)
        .map_err(|_| anyhow!("Failed to serialize component file properties".to_string()))?;
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, json)
        .await
        .map_err(|_| anyhow!("Failed to write component file properties".to_string()))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|_| anyhow!("Failed to rename component file properties".to_string()))
}

async fn load_metadata_from(
    root: &Path,
    component_id: &ComponentId,
    component_revision: ComponentRevision,
) -> anyhow::Result<LocalFileSystemComponentMetadata> {
    let path = root.join(metadata_filename(component_id, component_revision));

    let content = tokio::fs::read_to_string(path)
        .await
        .context("failed to read old metadata")?;

    let result = serde_json::from_str(&content)?;
    Ok(result)
}

fn metadata_filename(component_id: &ComponentId, component_revision: ComponentRevision) -> String {
    format!("{component_id}-{component_revision}.json")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LocalFileSystemComponentMetadata {
    pub component_id: ComponentId,
    pub revision: ComponentRevision,
    pub environment_id: EnvironmentId,
    pub application_id: ApplicationId,
    pub account_id: AccountId,
    pub size: u64,
    pub memories: Vec<LinearMemory>,
    pub known_exports: KnownExports,
    pub agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
    pub component_provision_config: ComponentProvisionConfig,
    pub component_name: String,
    pub wasm_filename: String,
    pub wasm_hash: golem_common::model::diff::Hash,
    pub agent_types: Vec<AgentTypeSchema>,
    pub oplog_processor_config: Option<OplogProcessorConfigDeclaration>,
    pub target_path: PathBuf,

    pub final_hash: Hash,
}

impl LocalFileSystemComponentMetadata {
    pub fn with_updated_hash(self) -> anyhow::Result<Self> {
        let diffable = ComponentDto::from(Component::from(self.clone())).to_diffable();
        Ok(Self {
            final_hash: diffable?.hash()?,
            ..self
        })
    }
}

impl From<LocalFileSystemComponentMetadata> for Component {
    fn from(value: LocalFileSystemComponentMetadata) -> Self {
        let mut metadata = ComponentMetadata::from_parts(
            value.known_exports,
            value.memories,
            value.agent_types,
            value.agent_type_provision_configs,
        )
        .with_component_provision_config(value.component_provision_config);
        if let Some(config) = value.oplog_processor_config {
            metadata.set_oplog_processor_config(config);
        }
        Self {
            id: value.component_id,
            revision: value.revision,
            environment_id: value.environment_id,
            application_id: value.application_id,
            account_id: value.account_id,
            account_email: golem_common::model::account::AccountEmail::new("test@golem"),
            application_name: ApplicationName::try_from("test-app".to_string()).unwrap(),
            environment_name: EnvironmentName::try_from("test-env").unwrap(),
            component_name: ComponentName(value.component_name),
            component_size: value.size,
            metadata,
            created_at: Default::default(),
            wasm_hash: value.wasm_hash,
            package_metadata: None,
            hash: value.final_hash,
            object_store_key: "".to_string(),
        }
    }
}

fn with_default_agent_provision_configs(
    mut provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
    agent_types: &[AgentTypeSchema],
) -> anyhow::Result<BTreeMap<AgentTypeName, AgentTypeProvisionConfig>> {
    for agent_type in agent_types {
        if let std::collections::btree_map::Entry::Vacant(entry) =
            provision_configs.entry(agent_type.type_name.clone())
        {
            let schema = golem_common::schema::config::ConfigSchema::from_declarations(
                &agent_type.schema,
                &agent_type.config,
                &golem_common::schema::config::ConfigOrigin {
                    file: agent_type.type_name.0.clone().into(),
                    path: vec!["config".into()],
                    layer: "code".into(),
                    package: None,
                },
            )?;
            let mut config = Vec::new();
            schema.apply_missing_defaults(&mut config);
            entry.insert(AgentTypeProvisionConfig {
                initial_permissions: default_test_agent_initial_permissions_for_account(
                    AccountEmail::new("test@golem"),
                )
                .to_polymorphic_card(),
                env: BTreeMap::new(),
                config: config.into_iter().map(ConfigBinding::from).collect(),
                plugins: Vec::new(),
                files: Vec::new(),
            });
        }
    }
    Ok(provision_configs)
}
