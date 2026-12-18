// Copyright 2024-2026 Golem Cloud
// SPDX-License-Identifier: LicenseRef-Golem-Source-License-1.1

use super::*;
use golem_common::model::component::ComponentName;
use golem_common::model::tool::ToolName;
use serde_json::Map;
use std::path::{Path, PathBuf};

pub const MAX_PACKAGES: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePin {
    pub source: String,
    pub version: String,
    pub digest: String,
}

pub type Pins = BTreeMap<String, FilePin>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackageSource<'a> {
    File(&'a str),
    Url(&'a str),
    Oci(&'a str),
}

impl<'a> PackageSource<'a> {
    pub fn parse(source: &'a str) -> Self {
        if let Some(reference) = source.strip_prefix("oci://") {
            Self::Oci(reference)
        } else if source.starts_with("https://") || source.starts_with("http://") {
            Self::Url(source)
        } else {
            Self::File(source)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error(
        "Too many packages (maximum {MAX_PACKAGES}); repair the manifest and rerun `golem install <source>`"
    )]
    Limit,
    #[error("Package {0:?} has no golem.lock entry; run `golem install <source>`")]
    Missing(String),
    #[error(
        "golem.lock entry {0:?} has no manifest entry; delete this entry from golem.lock if you no longer use the package, or run `golem install <source>` for {0:?}"
    )]
    Extra(String),
    #[error(
        "golem.lock entry {0:?} disagrees with the manifest ({1}); run `golem install <source>`"
    )]
    Mismatch(String, &'static str),
    #[error("Invalid golem.lock entry {name:?}; run `golem install <source>`: {cause:#}")]
    Invalid {
        name: String,
        #[source]
        cause: anyhow::Error,
    },
}

pub fn check_lock(manifest: &Pins, lock: &Pins) -> Result<(), LockError> {
    if manifest.len() > MAX_PACKAGES || lock.len() > MAX_PACKAGES {
        return Err(LockError::Limit);
    }
    for (name, expected) in manifest {
        let actual = lock
            .get(name)
            .ok_or_else(|| LockError::Missing(name.clone()))?;
        for (matches, field) in [
            (expected.source == actual.source, "source"),
            (expected.version == actual.version, "version"),
            (expected.digest == actual.digest, "digest"),
        ] {
            if !matches {
                return Err(LockError::Mismatch(name.clone(), field));
            }
        }
        let validate = || {
            ensure!(valid_name(name), "Invalid package name");
            ensure!(
                !actual.source.is_empty()
                    && actual.source.len() <= 4096
                    && !actual.source.contains('\0'),
                "Invalid package source"
            );
            validate_version(&actual.version)?;
            blob_path(&actual.digest)?;
            Ok(())
        };
        validate().map_err(|cause| LockError::Invalid {
            name: name.clone(),
            cause,
        })?;
    }
    if let Some(extra) = lock.keys().find(|key| !manifest.contains_key(*key)) {
        return Err(LockError::Extra(extra.clone()));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ExpandError {
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error("golem.lock entry {name:?} has a disallowed source: {cause:#}")]
    Source {
        name: String,
        #[source]
        cause: anyhow::Error,
    },
    #[error("golem.lock entry {name:?} ({location:?}, {digest}): {cause:#}")]
    Entry {
        name: String,
        location: String,
        digest: String,
        #[source]
        cause: anyhow::Error,
    },
}

/// The caller controls source authority, including authorization of cache hits. Preflight
/// runs for every pin before any cache, source, or unpack effect. A Golem tool can refuse
/// sources here without changing expansion.
#[async_trait::async_trait]
pub trait PackageReader: Send {
    fn authorize(&self, name: &str, pin: &FilePin) -> anyhow::Result<()>;
    // Return at most `limit` bytes, or an error. Invalid cache bytes are treated as a miss.
    async fn cached(&mut self, digest: &str, limit: u64) -> anyhow::Result<Option<Vec<u8>>>;
    async fn fetch(&mut self, pin: &FilePin, limit: u64) -> anyhow::Result<Vec<u8>>;
}

#[async_trait::async_trait]
pub trait PackageEffects: PackageReader {
    async fn cache(&mut self, digest: &str, verified: &[u8]) -> anyhow::Result<()>;
    // Paths are relative to `root` and contain only normal components. The caller must
    // use a fresh root or a confined filesystem view that does not follow symlinks.
    async fn create_dir(&mut self, root: &Path, relative: &Path) -> anyhow::Result<()>;
    async fn write_file(
        &mut self,
        root: &Path,
        relative: &Path,
        bytes: &[u8],
    ) -> anyhow::Result<()>;
}

#[derive(Clone, Debug, Default)]
pub struct ExpandedPackages {
    pub declarations: Declarations,
    pub components: BTreeMap<ComponentName, InstalledComponent>,
    pub agent_packages: BTreeMap<AgentTypeName, String>,
    pub calls: BTreeMap<String, BTreeSet<AgentTypeName>>,
}

#[derive(Clone, Debug)]
pub struct InstalledComponent {
    pub wasm_path: PathBuf,
    pub metadata: ExtractedComponentMetadata,
    pub package_metadata: golem_common::model::component::ComponentPackageMetadata,
}

/// Ordinary manifest declarations, separate from publisher metadata. Build commands,
/// includes, templates, and environment declarations cannot be supplied by a package.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Declarations {
    components: Map<String, Value>,
    agents: Map<String, Value>,
    tools: Map<String, Value>,
    #[serde(skip)]
    tool_packages: BTreeMap<String, String>,
}

impl Declarations {
    pub fn tool_package(&self, name: &str) -> Option<&str> {
        self.tool_packages.get(name).map(String::as_str)
    }
}

#[derive(Clone, Debug)]
pub struct ToolSelection {
    pub published: Option<ToolName>,
    pub local: ToolName,
}

/// An asset is relative to the root supplied by the materialization producer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum PackageAsset {
    Directory {
        layer: String,
    },
    File {
        layer: String,
        entry: Option<String>,
        digest: String,
        size: u64,
    },
}

/// Verified declarations and bounded output descriptions, without filesystem allocation.
#[derive(Clone, Debug, Default)]
pub struct PackageInspection {
    pins: Pins,
    cache_repairs: BTreeSet<String>,
    selected_tools: BTreeMap<String, Vec<ToolSelection>>,
    projected: ExpandedPackages,
    assets: BTreeMap<PathBuf, PackageAsset>,
}

impl PackageInspection {
    pub fn pins(&self) -> &Pins {
        &self.pins
    }

    pub fn selected_tools(&self) -> &BTreeMap<String, Vec<ToolSelection>> {
        &self.selected_tools
    }

    pub fn assets(&self) -> &BTreeMap<PathBuf, PackageAsset> {
        &self.assets
    }

    pub fn declarations(&self) -> &Declarations {
        &self.projected.declarations
    }

    pub fn bind(&self, root: &Path) -> ExpandedPackages {
        let mut bound = self.projected.clone();
        for component in bound.components.values_mut() {
            component.wasm_path = root.join(&component.wasm_path);
        }
        bound
    }

    pub fn identity(&self) -> anyhow::Result<String> {
        let bytes = serde_json::to_vec(&(&self.pins, &self.assets, &self.projected.declarations))?;
        Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
    }
}

pub async fn expand(
    manifest: &Pins,
    lock: &Pins,
    selected_tools: &BTreeMap<String, Vec<ToolSelection>>,
    unpack_root: &Path,
    effects: &mut impl PackageEffects,
) -> Result<ExpandedPackages, ExpandError> {
    let inspection = inspect(manifest, lock, selected_tools, effects).await?;
    materialize(&inspection, unpack_root, effects).await?;
    Ok(inspection.bind(unpack_root))
}

pub async fn inspect(
    manifest: &Pins,
    lock: &Pins,
    selected_tools: &BTreeMap<String, Vec<ToolSelection>>,
    reader: &mut impl PackageReader,
) -> Result<PackageInspection, ExpandError> {
    check_lock(manifest, lock)?;
    for (name, pin) in lock {
        reader
            .authorize(name, pin)
            .map_err(|cause| ExpandError::Source {
                name: name.clone(),
                cause,
            })?;
    }

    let mut inspection = PackageInspection {
        pins: lock.clone(),
        selected_tools: selected_tools.clone(),
        ..Default::default()
    };
    for (name, pin) in lock {
        let (package, uncached) = verified_source(name, pin, reader)
            .await
            .map_err(|cause| entry_error(name, pin, cause))?;
        if uncached.is_some() {
            inspection.cache_repairs.insert(name.clone());
        }
        project_one(
            &mut inspection,
            name,
            pin,
            &package,
            selected_tools.get(name).map(Vec::as_slice),
        )
        .map_err(|cause| entry_error(name, pin, cause))?;
    }
    Ok(inspection)
}

/// Repair cache misses observed during inspection without replacing extracted assets.
pub async fn populate_cache(
    inspection: &PackageInspection,
    effects: &mut impl PackageEffects,
) -> Result<(), ExpandError> {
    for (name, pin) in &inspection.pins {
        effects
            .authorize(name, pin)
            .map_err(|cause| ExpandError::Source {
                name: name.clone(),
                cause,
            })?;
    }
    for name in &inspection.cache_repairs {
        let pin = &inspection.pins[name];
        let result = async {
            let (_, uncached) = verified_source(name, pin, effects).await?;
            if let Some(bytes) = uncached {
                effects.cache(&pin.digest, &bytes).await?;
            }
            Ok(())
        }
        .await;
        result.map_err(|cause| entry_error(name, pin, cause))?;
    }
    Ok(())
}

pub async fn materialize(
    inspection: &PackageInspection,
    root: &Path,
    effects: &mut impl PackageEffects,
) -> Result<(), ExpandError> {
    // Revalidate every input before the first cache or asset write. Payloads are
    // read again per package so inspection does not retain all package bytes.
    inspect(
        &inspection.pins,
        &inspection.pins,
        &inspection.selected_tools,
        effects,
    )
    .await?;
    for (name, pin) in &inspection.pins {
        let result = async {
            let (package, uncached) = verified_source(name, pin, effects).await?;
            if let Some(bytes) = uncached {
                effects.cache(&pin.digest, &bytes).await?;
            }
            let mut archives = BTreeMap::new();
            for (path, asset) in inspection
                .assets
                .iter()
                .filter(|(path, _)| path.starts_with(name))
            {
                match asset {
                    PackageAsset::Directory { .. } => effects.create_dir(root, path).await?,
                    PackageAsset::File { layer, entry, .. } => {
                        let blob = package.blob(layer).context("Missing package blob")?;
                        let bytes = match entry {
                            None => blob,
                            Some(entry) => {
                                if !archives.contains_key(layer) {
                                    archives.insert(layer.clone(), super::archive_entries(blob)?);
                                }
                                archives[layer]
                                    .get(entry)
                                    .context("Missing package archive entry")?
                            }
                        };
                        effects.write_file(root, path, bytes).await?;
                    }
                }
            }
            Ok(())
        }
        .await;
        result.map_err(|cause| entry_error(name, pin, cause))?;
    }
    Ok(())
}

fn entry_error(name: &str, pin: &FilePin, cause: anyhow::Error) -> ExpandError {
    ExpandError::Entry {
        name: name.into(),
        location: pin.source.clone(),
        digest: pin.digest.clone(),
        cause,
    }
}

async fn verified_source(
    name: &str,
    pin: &FilePin,
    reader: &mut impl PackageReader,
) -> anyhow::Result<(ValidatedPackage, Option<Vec<u8>>)> {
    let verify = |bytes: &[u8]| {
        ensure!(
            bytes.len() as u64 <= MAX_PACKAGE_BYTES,
            "Package size limit exceeded"
        );
        let package = read(bytes)?;
        ensure!(
            package.digest() == pin.digest,
            "Package digest mismatch: expected {}, found {}",
            pin.digest,
            package.digest()
        );
        let identity = &package.config().package;
        ensure!(
            identity.name == name && identity.version == pin.version,
            "Package identity mismatch: expected {name}@{}, found {}@{}",
            pin.version,
            identity.name,
            identity.version
        );
        Ok(package)
    };
    let cached = reader.cached(&pin.digest, MAX_PACKAGE_BYTES).await?;
    let cached = cached.and_then(|bytes| verify(&bytes).ok());
    match cached {
        Some(package) => Ok((package, None)),
        None => {
            let bytes = reader.fetch(pin, MAX_PACKAGE_BYTES).await?;
            let package = verify(&bytes)
                .context("Could not verify the source package digest and identity")?;
            Ok((package, Some(bytes)))
        }
    }
}

fn project_one(
    inspection: &mut PackageInspection,
    name: &str,
    pin: &FilePin,
    package: &ValidatedPackage,
    selections: Option<&[ToolSelection]>,
) -> anyhow::Result<()> {
    let output = &mut inspection.projected;
    let mut selected = BTreeMap::new();
    if let Some(selections) = selections {
        let available = package
            .config()
            .components
            .values()
            .flat_map(|component| component.tools.keys())
            .collect::<BTreeSet<_>>();
        let list = || {
            available
                .iter()
                .map(|tool| tool.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        for selection in selections {
            let published = if let Some(published) = &selection.published {
                published
            } else {
                ensure!(
                    available.len() == 1,
                    "Set tools.{}.tool to select a member; available tools: {}",
                    selection.local,
                    list()
                );
                available.first().copied().expect("one published tool")
            };
            ensure!(
                available.contains(published),
                "Unknown tool {published:?}; available tools: {}",
                list()
            );
            if let Some((_, previous)) =
                selected.insert(published.as_str(), (published, &selection.local))
            {
                bail!(
                    "Package {name:?} tool {published:?} is selected by both tools.{previous} and tools.{}",
                    selection.local
                );
            }
        }
    }

    let config = package.config();
    for agent in config
        .components
        .values()
        .flat_map(|c| &c.metadata.agent_types)
    {
        if let Some(previous) = output
            .agent_packages
            .insert(agent.type_name.clone(), name.into())
        {
            bail!(
                "Duplicate installed agent type {} in packages {previous:?} and {name:?}",
                agent.type_name
            );
        }
    }
    if !config.package.calls.is_empty() {
        output
            .calls
            .insert(name.into(), config.package.calls.clone());
    }

    let mut unpack = Projection {
        package,
        prefix: PathBuf::from(name),
        written: BTreeSet::new(),
        assets: &mut inspection.assets,
        remaining_entries: MAX_ENTRIES,
    };
    let mut middleware = Map::new();
    for (component, spec) in &package.config().components {
        let mut metadata = spec.metadata.clone();
        let mut tool_guest_names = BTreeMap::new();
        if selections.is_some() {
            metadata.tools.retain_mut(|tool| {
                let Some(&(published, local)) = tool.name().and_then(|name| selected.get(name))
                else {
                    return false;
                };
                if !spec.tools.contains_key(published) {
                    return false;
                }
                if local != published {
                    tool_guest_names.insert(local.clone(), published.clone());
                    tool.commands.nodes[0].name = local.to_string();
                }
                true
            });
        }
        let component = component.as_str();
        let wasm = unpack.blob(&spec.wasm, "wasm", false)?;
        let mut declaration = unpack.provision(&spec.provision)?;
        declaration.insert("componentWasm".into(), json!(wasm));
        insert(&mut output.declarations.components, component, declaration)?;
        output.components.insert(
            ComponentName(component.into()),
            InstalledComponent {
                wasm_path: wasm,
                metadata,
                package_metadata: golem_common::model::component::ComponentPackageMetadata {
                    source: pin.source.clone(),
                    package_digest: pin.digest.clone(),
                    layer_digest: spec.wasm.clone(),
                    tool_guest_names,
                },
            },
        );
        for (name, provision) in &spec.agents {
            insert(
                &mut output.declarations.agents,
                name.as_str(),
                unpack.provision(provision)?,
            )?;
        }
        for (tool, provision) in &spec.tools {
            let tool = if selections.is_some() {
                let Some(&(_, local)) = selected.get(tool.as_str()) else {
                    continue;
                };
                local
            } else {
                tool
            };
            let mut declaration = unpack.provision(provision)?;
            declaration.insert("component".into(), json!(component));
            ensure!(
                tool.as_str() != "middleware",
                "Installed tool name 'middleware' is reserved"
            );
            if let Some(previous) = output.declarations.tool_package(tool.as_str()) {
                bail!(
                    "Tool {tool:?} is declared by both package {previous:?} and package {name:?}"
                );
            }
            insert(&mut output.declarations.tools, tool.as_str(), declaration)?;
            output
                .declarations
                .tool_packages
                .insert(tool.to_string(), name.to_owned());
        }
        for (name, provision) in &spec.tool_middlewares {
            let mut declaration = unpack.provision(provision)?;
            declaration.insert("component".into(), json!(component));
            insert(&mut middleware, name.as_str(), declaration)?;
        }
    }
    if !middleware.is_empty() {
        let all = output
            .declarations
            .tools
            .entry("middleware")
            .or_insert_with(|| json!({}));
        for (name, declaration) in middleware {
            insert(
                all.as_object_mut().unwrap(),
                &name,
                declaration.as_object().unwrap().clone(),
            )?;
        }
    }
    Ok(())
}

fn insert(
    map: &mut Map<String, Value>,
    name: &str,
    declaration: Map<String, Value>,
) -> anyhow::Result<()> {
    ensure!(
        !map.contains_key(name),
        "Duplicate installed declaration {name:?}"
    );
    map.insert(name.into(), Value::Object(declaration));
    Ok(())
}

struct Projection<'a> {
    package: &'a ValidatedPackage,
    prefix: PathBuf,
    assets: &'a mut BTreeMap<PathBuf, PackageAsset>,
    written: BTreeSet<PathBuf>,
    remaining_entries: usize,
}

impl Projection<'_> {
    fn blob(&mut self, digest: &str, kind: &str, archive: bool) -> anyhow::Result<PathBuf> {
        let hex = digest
            .strip_prefix("sha256:")
            .context("Missing SHA-256 digest")?;
        blob_path(digest)?;
        let relative = self.prefix.join(kind).join(hex);
        if self.written.insert(relative.clone()) {
            let bytes = self.package.blob(digest).context("Missing package blob")?;
            if archive {
                let entries = super::archive_entries_with_limit(bytes, self.remaining_entries)?;
                self.remaining_entries -= entries.len();
                self.assets.insert(
                    relative.clone(),
                    PackageAsset::Directory {
                        layer: digest.into(),
                    },
                );
                for (name, contents) in entries {
                    let path = Path::new(&name);
                    ensure!(
                        path.components()
                            .all(|part| matches!(part, std::path::Component::Normal(_))),
                        "Unsafe unpack path {name:?}"
                    );
                    self.assets.insert(
                        relative.join(path),
                        PackageAsset::File {
                            layer: digest.into(),
                            entry: Some(name),
                            digest: format!("sha256:{:x}", Sha256::digest(&contents)),
                            size: contents.len() as u64,
                        },
                    );
                }
            } else {
                self.remaining_entries = self
                    .remaining_entries
                    .checked_sub(1)
                    .context("Too many unpacked entries")?;
                self.assets.insert(
                    relative.clone(),
                    PackageAsset::File {
                        layer: digest.into(),
                        entry: None,
                        digest: digest.into(),
                        size: bytes.len() as u64,
                    },
                );
            }
        }
        Ok(relative)
    }

    fn provision(&mut self, spec: &PackageProvision) -> anyhow::Result<Map<String, Value>> {
        let mut config = spec.config.clone();
        for file in &spec.file_defaults {
            let path = self.blob(
                &file.digest,
                if file.directory {
                    "directories"
                } else {
                    "files"
                },
                file.directory,
            )?;
            replace_config_value(&mut config, &file.path, json!(path))?;
        }
        let mut result = Map::new();
        if !config.is_null() {
            result.insert("config".into(), config);
        }
        if !spec.env.is_empty() {
            result.insert("env".into(), json!(spec.env));
        }
        if let Some(card) = &spec.initial_card {
            result.insert("initialCard".into(), json!(card));
        }
        if !spec.plugins.is_empty() {
            result.insert("plugins".into(), json!(spec.plugins));
        }
        if let Some(files) = &spec.files {
            let dir = self.blob(&files.layer, "initial-files", true)?;
            let files = files.entries.iter().map(|(name, file)| json!({
                "sourcePath": dir.join(name), "targetPath": file.target, "permissions": file.permissions,
            })).collect::<Vec<_>>();
            result.insert("files".into(), json!(files));
        }
        Ok(result)
    }
}
