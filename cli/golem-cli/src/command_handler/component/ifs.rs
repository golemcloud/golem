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

use crate::client::check_http_response_success;
use crate::log::{LogColorize, LogIndent, log_action};
use crate::model::app::{
    CanonicalFilePathWithPermissions, InitialComponentFile, InitialComponentFileSource,
};
use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use async_zip::tokio::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use futures_util::TryStreamExt;
use futures_util::io::copy;
use golem_common::model::component::ArchiveFilePath;
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::{NamedTempFile, TempDir};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReadDirStream;
use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::io::StreamReader;
use tracing::debug;
use url::Url;

pub struct LoadedInitialFile {
    pub content: Arc<NamedTempFile>,
    pub content_hash: blake3::Hash,
    pub size: u64,
    pub target: CanonicalFilePathWithPermissions,
}

#[derive(Debug, Clone)]
pub struct HashedFile {
    pub hash: blake3::Hash,
    pub target: CanonicalFilePathWithPermissions,
}

#[derive(Debug)]
pub struct ComponentFilesArchive {
    pub archive_path: PathBuf,
    _temp_dir: TempDir, // archive_path is only valid as long as this is alive
}

impl ComponentFilesArchive {
    pub async fn open_archive(&self) -> anyhow::Result<File> {
        File::open(&self.archive_path).await.with_context(|| {
            anyhow!(
                "Failed to open IFS archive: {}",
                self.archive_path.display()
            )
        })
    }
}

pub struct IfsFileManager {
    client: reqwest::Client,
    hash_cache: Mutex<HashMap<String, (blake3::Hash, u64)>>,
}

fn source_key(source: &Url) -> String {
    source.as_str().to_string()
}

fn archive_file_name_for_source(source: &Url) -> String {
    let file_name = source
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .unwrap_or("file");

    let sanitized = file_name
        .chars()
        .map(|ch| match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => ch,
            _ => '_',
        })
        .collect::<String>();

    if sanitized.is_empty() {
        "file".to_string()
    } else {
        sanitized
    }
}

fn add_counter_suffix(file_name: &str, counter: usize) -> String {
    if counter <= 1 {
        return file_name.to_string();
    }

    match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            format!("{stem}-{counter}.{ext}")
        }
        _ => format!("{file_name}-{counter}"),
    }
}

pub fn resolve_archive_paths_for_sources<I>(
    sources: I,
) -> anyhow::Result<BTreeMap<String, ArchiveFilePath>>
where
    I: IntoIterator<Item = Url>,
{
    let unique_sources: BTreeSet<Url> = sources.into_iter().collect();
    let mut used_archive_paths: HashSet<String> = HashSet::new();
    let mut result = BTreeMap::new();

    for source in unique_sources {
        let file_name = archive_file_name_for_source(&source);
        let mut counter = 1;

        let archive_path = loop {
            let candidate_name = add_counter_suffix(&file_name, counter);
            let candidate_path = format!("/.golem-ifs/{candidate_name}");

            if used_archive_paths.insert(candidate_path.clone()) {
                break candidate_path;
            }

            counter += 1;
        };

        let archive_path = ArchiveFilePath::from_abs_str(&archive_path)
            .map_err(|err| anyhow!("Invalid generated archive path {archive_path}: {err}"))?;

        result.insert(source_key(&source), archive_path);
    }

    Ok(result)
}

pub async fn expand_component_files(
    component_files: &[InitialComponentFile],
) -> anyhow::Result<Vec<InitialComponentFile>> {
    let mut expanded = Vec::new();

    for component_file in component_files {
        let scheme = component_file.source.as_url().scheme();
        match scheme {
            "file" | "" => {
                expanded.extend(expand_local_component_file(component_file, None).await?)
            }
            _ => expanded.push(component_file.clone()),
        }
    }

    Ok(expanded)
}

pub(super) async fn expand_package_files(
    files: &[InitialComponentFile],
    root: &Path,
) -> anyhow::Result<Vec<InitialComponentFile>> {
    let mut expanded = Vec::new();
    for file in files {
        anyhow::ensure!(
            file.source.as_url().scheme() == "file",
            "Package initial files must be local"
        );
        expanded.extend(expand_local_component_file(file, Some(root)).await?);
    }
    Ok(expanded)
}

async fn expand_local_component_file(
    component_file: &InitialComponentFile,
    package_root: Option<&Path>,
) -> anyhow::Result<Vec<InitialComponentFile>> {
    let source_path = component_file.source.as_url().to_file_path().map_err(|_| {
        anyhow!(
            "Failed to convert local IFS file URL to path: {}",
            component_file.source.as_url()
        )
    })?;
    if package_root.is_none() && !source_path.is_dir() {
        return Ok(vec![component_file.clone()]);
    }

    let mut result = Vec::new();
    let mut visited_dirs = HashSet::new();
    let mut queue: VecDeque<(PathBuf, CanonicalFilePathWithPermissions)> =
        vec![(source_path, component_file.target.clone())].into();

    while let Some((path, target)) = queue.pop_front() {
        let path = if let Some(root) = package_root {
            let path = tokio::fs::canonicalize(&path)
                .await
                .with_context(|| format!("Cannot resolve initial file {}", path.display()))?;
            anyhow::ensure!(
                path.starts_with(root),
                "Package initial file leaves the application root"
            );
            anyhow::ensure!(
                path.is_file() || path.is_dir(),
                "Package initial-file source must be a regular file or directory"
            );
            path
        } else {
            path
        };
        if path.is_dir() {
            let canonical_path = tokio::fs::canonicalize(&path)
                .await
                .with_context(|| anyhow!("Error canonicalizing directory: {}", path.display()))?;
            if !visited_dirs.insert(canonical_path) {
                continue;
            }

            let read_dir = tokio::fs::read_dir(&path)
                .await
                .with_context(|| anyhow!("Error reading directory: {}", path.display()))?;
            let mut read_dir_stream = ReadDirStream::new(read_dir);
            let mut entries = Vec::new();

            while let Some(entry) = read_dir_stream.next().await {
                entries.push(entry.context("Error reading directory entry")?);
            }

            entries.sort_by_key(|a| a.file_name());

            for entry in entries {
                let next_path = entry.path();
                let file_name = entry.file_name().into_string().map_err(|_| {
                    anyhow!("Error converting file name to string: Contains non-unicode data")
                })?;

                let mut new_target = target.clone();
                new_target
                    .extend_path(file_name.as_str())
                    .map_err(|err| anyhow!("Error extending path: {err}"))?;

                queue.push_back((next_path, new_target));
            }
        } else {
            let source = Url::from_file_path(&path).map_err(|_| {
                anyhow!(
                    "Failed to convert local IFS file path to URL: {}",
                    path.display()
                )
            })?;
            let source = InitialComponentFileSource::new(source.as_str(), Path::new("/golem.yaml"))
                .map_err(|err| anyhow!("Invalid expanded local IFS file URL: {err}"))?;

            result.push(InitialComponentFile { source, target });
        }
    }

    Ok(result)
}

impl IfsFileManager {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            hash_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn into_file_sizes(self) -> BTreeMap<String, u64> {
        self.hash_cache
            .into_inner()
            .into_iter()
            .map(|(source, (_, size))| (source, size))
            .collect()
    }

    pub async fn load_initial_files(
        &self,
        component_files: &[InitialComponentFile],
    ) -> anyhow::Result<Vec<LoadedInitialFile>> {
        let loader = InitialFileLoader {
            client: self.client.clone(),
        };
        let component_files = expand_component_files(component_files).await?;
        let mut result = Vec::new();
        for component_file in &component_files {
            result.extend(self.process_component_file(&loader, component_file).await?);
        }
        Ok(result)
    }

    pub async fn build_files_archive(
        &self,
        component_files: &[InitialComponentFile],
    ) -> anyhow::Result<ComponentFilesArchive> {
        log_action("Creating", "IFS archive");
        let _indent = LogIndent::new();

        let temp_dir = tempfile::Builder::new()
            .prefix("golem-cli-zip")
            .tempdir()
            .with_context(|| "Error creating temporary dir for IFS archive")?;
        let archive_path = temp_dir.path().join("data.zip");
        let zip_file = File::create(&archive_path)
            .await
            .with_context(|| "Error creating zip file for IFS archive")?;
        let mut zip_writer = ZipFileWriter::with_tokio(zip_file);

        let component_files = expand_component_files(component_files).await?;

        let sources = component_files
            .iter()
            .map(|file| {
                let source = file.source.as_url().clone();
                (source_key(&source), source)
            })
            .collect::<BTreeMap<_, _>>();
        let source_count = sources.len();
        let archive_path_map = resolve_archive_paths_for_sources(sources.values().cloned())?;

        for (key, source) in sources {
            let archive_path = archive_path_map
                .get(&key)
                .ok_or_else(|| anyhow!("Missing archive path mapping for source {}", source))?;

            let zip_entry_name = archive_path.to_rel_string();
            let builder = ZipEntryBuilder::new(zip_entry_name.clone().into(), Compression::Deflate);

            debug!(entry = %zip_entry_name, "Adding entry to IFS archive");

            let mut entry_writer =
                zip_writer
                    .write_entry_stream(builder)
                    .await
                    .with_context(|| {
                        anyhow!("Error opening zip entry for IFS archive {}", zip_entry_name)
                    })?;

            match source.scheme() {
                "file" | "" => {
                    let path = source.to_file_path().map_err(|_| {
                        anyhow!("Failed to convert local IFS file URL to path: {source}")
                    })?;
                    debug!(path = %path.display(), "Loading local IFS file");
                    let mut input = File::open(&path)
                        .await
                        .with_context(|| {
                            anyhow!("Error reading local IFS file: {}", path.display())
                        })?
                        .compat();
                    copy(&mut input, &mut entry_writer).await.with_context(|| {
                        anyhow!("Error writing zip entry for IFS archive {}", zip_entry_name)
                    })?;
                }
                "http" | "https" => {
                    debug!(url = %source, "Downloading remote IFS file");
                    let response = self
                        .client
                        .get(source.clone())
                        .send()
                        .await
                        .with_context(|| anyhow!("Failed to download remote IFS file: {source}"))?;
                    let response = check_http_response_success(response).await?;
                    let stream = response.bytes_stream().map_err(std::io::Error::other);
                    let mut input = StreamReader::new(stream).compat();
                    copy(&mut input, &mut entry_writer).await.with_context(|| {
                        anyhow!("Error writing zip entry for IFS archive {}", zip_entry_name)
                    })?;
                }
                scheme => bail!("Unsupported scheme '{scheme}' for IFS file: {source}"),
            }

            entry_writer.close().await.with_context(|| {
                anyhow!("Error closing zip entry for IFS archive {}", zip_entry_name)
            })?;
        }

        zip_writer.close().await.with_context(|| {
            anyhow!(
                "Error closing zip file for IFS archive {}",
                archive_path.display()
            )
        })?;

        log_action(
            "Created",
            format!("IFS archive with {source_count} unique source files"),
        );

        Ok(ComponentFilesArchive {
            _temp_dir: temp_dir,
            archive_path,
        })
    }

    pub async fn collect_file_hashes(
        &self,
        component_name: &str,
        component_files: &[InitialComponentFile],
    ) -> anyhow::Result<Vec<HashedFile>> {
        if component_files.is_empty() {
            return Ok(Vec::new());
        }

        let file_processor = FileHasher {
            client: self.client.clone(),
            cache: &self.hash_cache,
        };

        log_action(
            "Calculating hashes",
            format!(
                "for manifest IFS files, component: {}",
                component_name.log_color_highlight()
            ),
        );
        let _indent = LogIndent::new();

        let component_files = expand_component_files(component_files).await?;

        validate_unique_targets(&component_files)?;

        let mut hashes = Vec::with_capacity(component_files.len());
        for component_file in &component_files {
            hashes.extend(
                self.process_component_file(&file_processor, component_file)
                    .await?,
            );
        }

        Ok(hashes)
    }

    async fn process_component_file<R>(
        &self,
        file_processor: &dyn FileProcessor<R>,
        component_file: &InitialComponentFile,
    ) -> anyhow::Result<Vec<R>> {
        let scheme = component_file.source.as_url().scheme();
        match scheme {
            "file" | "" => {
                self.process_local_path(file_processor, component_file)
                    .await
            }
            "http" | "https" => self
                .process_remote_file(file_processor, component_file)
                .await
                .map(|f| vec![f]),
            _ => Err(anyhow!(
                "Unsupported scheme '{}' for IFS file: {}",
                scheme,
                component_file.source.as_url()
            )),
        }
    }

    async fn process_local_path<R>(
        &self,
        file_processor: &dyn FileProcessor<R>,
        component_file: &InitialComponentFile,
    ) -> anyhow::Result<Vec<R>> {
        // if it's a directory, we need to recursively load all files and combine them with their target paths and permissions.
        let source_path = component_file.source.as_url().to_file_path().map_err(|_| {
            anyhow!(
                "Invalid local initial-file URL: {}",
                component_file.source.as_url()
            )
        })?;

        let mut results: Vec<R> = vec![];
        let mut visited_dirs = HashSet::new();
        let mut queue: VecDeque<(PathBuf, CanonicalFilePathWithPermissions)> =
            vec![(source_path, component_file.target.clone())].into();

        while let Some((path, target)) = queue.pop_front() {
            if path.is_dir() {
                let canonical_path = tokio::fs::canonicalize(&path).await.with_context(|| {
                    anyhow!("Error canonicalizing directory: {}", path.display())
                })?;
                if !visited_dirs.insert(canonical_path) {
                    continue;
                }

                let read_dir = tokio::fs::read_dir(&path)
                    .await
                    .with_context(|| anyhow!("Error reading directory: {}", path.display()))?;
                let mut read_dir_stream = ReadDirStream::new(read_dir);
                let mut entries = Vec::new();

                while let Some(entry) = read_dir_stream.next().await {
                    entries.push(entry.context("Error reading directory entry")?);
                }

                entries.sort_by_key(|a| a.file_name());

                for entry in entries {
                    let next_path = entry.path();
                    let file_name = entry.file_name().into_string().map_err(|_| {
                        anyhow!(
                            "Error converting file name to string: Contains non-unicode data"
                                .to_string(),
                        )
                    })?;

                    let mut new_target = target.clone();
                    new_target
                        .extend_path(file_name.as_str())
                        .map_err(|err| anyhow!("Error extending path: {err}"))?;

                    queue.push_back((next_path, new_target));
                }
            } else {
                results.push(file_processor.process_local_file(&path, &target).await?);
            }
        }
        Ok(results)
    }

    async fn process_remote_file<R>(
        &self,
        file_processor: &dyn FileProcessor<R>,
        component_file: &InitialComponentFile,
    ) -> anyhow::Result<R> {
        file_processor
            .process_remote_file(component_file.source.as_url(), &component_file.target)
            .await
    }
}

#[async_trait]
trait FileProcessor<R> {
    async fn process_local_file(
        &self,
        path: &Path,
        target: &CanonicalFilePathWithPermissions,
    ) -> anyhow::Result<R>;

    async fn process_remote_file(
        &self,
        url: &Url,
        target: &CanonicalFilePathWithPermissions,
    ) -> anyhow::Result<R>;
}

struct InitialFileLoader {
    client: reqwest::Client,
}

#[async_trait]
impl FileProcessor<LoadedInitialFile> for InitialFileLoader {
    async fn process_local_file(
        &self,
        path: &Path,
        target: &CanonicalFilePathWithPermissions,
    ) -> anyhow::Result<LoadedInitialFile> {
        log_action(
            "Loading",
            format!(
                "local IFS file: {}",
                path.display().to_string().log_color_highlight()
            ),
        );

        let mut source = File::open(path)
            .await
            .with_context(|| anyhow!("Error reading local IFS file: {}", path.display()))?;
        let (content, content_hash, size) = stream_to_temp_file(&mut source).await?;
        Ok(LoadedInitialFile {
            content,
            content_hash,
            size,
            target: target.clone(),
        })
    }

    async fn process_remote_file(
        &self,
        url: &Url,
        target: &CanonicalFilePathWithPermissions,
    ) -> anyhow::Result<LoadedInitialFile> {
        log_action(
            "Downloading",
            format!("remote IFS file: {}", url.as_str().log_color_highlight()),
        );

        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .with_context(|| anyhow!("Failed to download remote IFS file: {}", url))?;
        let response = check_http_response_success(response).await?;
        let temp_file = Arc::new(NamedTempFile::new()?);
        let mut destination = File::from_std(temp_file.reopen()?);
        let mut hasher = blake3::Hasher::new();
        let mut size = 0_u64;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.with_context(|| anyhow!("Failed to stream remote IFS file: {}", url))?;
            destination.write_all(&chunk).await?;
            hasher.update(&chunk);
            size = size
                .checked_add(chunk.len() as u64)
                .context("Initial file is too large")?;
        }
        destination.flush().await?;
        Ok(LoadedInitialFile {
            content: temp_file,
            content_hash: hasher.finalize(),
            size,
            target: target.clone(),
        })
    }
}

async fn stream_to_temp_file(
    source: &mut File,
) -> anyhow::Result<(Arc<NamedTempFile>, blake3::Hash, u64)> {
    let temp_file = Arc::new(NamedTempFile::new()?);
    let mut destination = File::from_std(temp_file.reopen()?);
    let mut hasher = blake3::Hasher::new();
    let mut size = 0_u64;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = source.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        destination.write_all(&buffer[..read]).await?;
        hasher.update(&buffer[..read]);
        size = size
            .checked_add(read as u64)
            .context("Initial file is too large")?;
    }
    destination.flush().await?;
    Ok((temp_file, hasher.finalize(), size))
}

struct FileHasher<'a> {
    client: reqwest::Client,
    cache: &'a Mutex<HashMap<String, (blake3::Hash, u64)>>,
}

#[async_trait]
impl FileProcessor<HashedFile> for FileHasher<'_> {
    async fn process_local_file(
        &self,
        path: &Path,
        target: &CanonicalFilePathWithPermissions,
    ) -> anyhow::Result<HashedFile> {
        let source = Url::from_file_path(path).map_err(|_| {
            anyhow!(
                "Failed to convert local IFS file path to URL: {}",
                path.display()
            )
        })?;
        let key = source_key(&source);
        if let Some((hash, _)) = self.cache.lock().await.get(&key).copied() {
            return Ok(HashedFile {
                hash,
                target: target.clone(),
            });
        }

        debug!(path = %path.display(), "Calculating hash for local IFS file");

        let mut hasher = blake3::Hasher::new();
        hasher
            .update_reader(
                std::fs::File::open(path)
                    .with_context(|| anyhow!("Error reading local IFS file: {}", path.display()))?,
            )
            .with_context(|| anyhow!("Failed to hash local IFS file: {}", path.display()))?;

        let hash = hasher.finalize();
        self.cache.lock().await.insert(key, (hash, hasher.count()));

        Ok(HashedFile {
            hash,
            target: target.clone(),
        })
    }

    async fn process_remote_file(
        &self,
        url: &Url,
        target: &CanonicalFilePathWithPermissions,
    ) -> anyhow::Result<HashedFile> {
        let key = source_key(url);
        if let Some((hash, _)) = self.cache.lock().await.get(&key).copied() {
            return Ok(HashedFile {
                hash,
                target: target.clone(),
            });
        }

        debug!(url = %url, "Calculating hash for remote IFS file");
        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .with_context(|| anyhow!("Failed to stream remote IFS file: {}", url))?;

        let response = check_http_response_success(response).await?;

        let mut hasher = blake3::Hasher::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes =
                chunk.with_context(|| anyhow!("Failed to stream remote IFS file: {}", url))?;
            hasher.update(&bytes);
        }

        let hash = hasher.finalize();
        self.cache.lock().await.insert(key, (hash, hasher.count()));

        Ok(HashedFile {
            hash,
            target: target.clone(),
        })
    }
}

// Backstop for duplicate IFS targets that only appear after directory sources are
// expanded at build time. Literal duplicate targets are also caught earlier during
// manifest validation (see `AppBuilder::validate_unique_file_targets` in `model/app.rs`).
fn validate_unique_targets(component_files: &[InitialComponentFile]) -> anyhow::Result<()> {
    let non_unique_target_paths = component_files
        .iter()
        .map(|file| file.target.path.as_path())
        .counts()
        .into_iter()
        .filter(|&(_, count)| count > 1)
        .map(|(path, _)| path)
        .collect::<Vec<_>>();

    if !non_unique_target_paths.is_empty() {
        bail!(
            "Found duplicated IFS targets: {}",
            non_unique_target_paths.into_iter().join(", ")
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{IfsFileManager, expand_component_files, resolve_archive_paths_for_sources};
    use crate::model::app::{
        CanonicalFilePathWithPermissions, InitialComponentFile, InitialComponentFileSource,
    };
    use async_zip::tokio::read::seek::ZipFileReader;
    use golem_common::model::component::{
        AgentFilePermissions, ArchiveFilePath, CanonicalFilePath,
    };
    use std::collections::BTreeMap;
    use std::path::Path;
    use test_r::test;
    use tokio::io::BufReader;
    use url::Url;

    #[cfg(unix)]
    mod unix {
        use super::*;
        use test_r::test;

        #[test]
        async fn package_initial_files_stay_inside_the_application() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("app");
            let files = root.join("files");
            std::fs::create_dir_all(&files).unwrap();
            let outside = temp.path().join("outside.txt");
            std::fs::write(&outside, "not part of the application").unwrap();
            std::os::unix::fs::symlink(outside, files.join("link.txt")).unwrap();
            let source = Url::from_file_path(files).unwrap();
            let entry = InitialComponentFile {
                source: InitialComponentFileSource::new(source.as_str(), Path::new("/golem.yaml"))
                    .unwrap(),
                target: CanonicalFilePathWithPermissions {
                    path: CanonicalFilePath::from_abs_str("/files").unwrap(),
                    permissions: AgentFilePermissions::ReadOnly,
                },
            };
            let root = std::fs::canonicalize(root).unwrap();
            let error =
                match crate::command_handler::component::ifs::expand_package_files(&[entry], &root)
                    .await
                {
                    Ok(_) => panic!("An initial file outside the application was staged"),
                    Err(error) => error,
                };
            assert!(error.to_string().contains("leaves the application root"));
        }
    }

    #[test]
    fn archive_path_uses_counter_on_name_collision() {
        let first_source = Url::parse("file:///tmp/a/main.ts").unwrap();
        let second_source = Url::parse("file:///tmp/b/main.ts").unwrap();
        let other_source = Url::parse("file:///tmp/a/other-main.ts").unwrap();

        let paths: BTreeMap<String, _> = resolve_archive_paths_for_sources(vec![
            first_source.clone(),
            second_source.clone(),
            other_source.clone(),
        ])
        .unwrap();

        assert_eq!(
            paths,
            BTreeMap::from([
                (
                    first_source.to_string(),
                    ArchiveFilePath::from_abs_str("/.golem-ifs/main.ts").unwrap()
                ),
                (
                    second_source.to_string(),
                    ArchiveFilePath::from_abs_str("/.golem-ifs/main-2.ts").unwrap()
                ),
                (
                    other_source.to_string(),
                    ArchiveFilePath::from_abs_str("/.golem-ifs/other-main.ts").unwrap()
                ),
            ])
        );
    }

    #[test]
    fn local_directory_sources_expand_to_leaf_targets() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source_dir = temp_dir.path().join("workspace");
        std::fs::create_dir_all(source_dir.join("nested")).unwrap();
        std::fs::write(source_dir.join(".keep"), "seed").unwrap();
        std::fs::write(source_dir.join("nested").join("file.txt"), "nested").unwrap();

        let source = Url::from_file_path(&source_dir).unwrap();
        let files = vec![InitialComponentFile {
            source: InitialComponentFileSource::new(source.as_str(), Path::new("/golem.yaml"))
                .unwrap(),
            target: CanonicalFilePathWithPermissions {
                path: CanonicalFilePath::from_abs_str("/workspace").unwrap(),
                permissions: AgentFilePermissions::ReadWrite,
            },
        }];

        let expanded = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(expand_component_files(&files))
            .unwrap();
        let targets = expanded
            .iter()
            .map(|file| file.target.path.to_abs_string())
            .collect::<Vec<_>>();

        assert_eq!(
            targets,
            vec!["/workspace/.keep", "/workspace/nested/file.txt"]
        );
        assert!(
            expanded
                .iter()
                .all(|file| file.target.permissions == AgentFilePermissions::ReadWrite)
        );
    }

    fn local_file(source: &Path, target: &str) -> InitialComponentFile {
        let source = Url::from_file_path(source).unwrap();
        InitialComponentFile {
            source: InitialComponentFileSource::new(source.as_str(), Path::new("/golem.yaml"))
                .unwrap(),
            target: CanonicalFilePathWithPermissions {
                path: CanonicalFilePath::from_abs_str(target).unwrap(),
                permissions: AgentFilePermissions::ReadOnly,
            },
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn failed_hash_pass_does_not_cache_partial_file_measurements() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let source = format!("http://{}/file", listener.local_addr()?);
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            for response in [
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello",
                "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello world!",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![];
                while !request.ends_with(b"\r\n\r\n") {
                    assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
                }
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        }));
        let files = [InitialComponentFile {
            source: InitialComponentFileSource::new(&source, Path::new("/golem.yaml")).unwrap(),
            target: CanonicalFilePathWithPermissions {
                path: CanonicalFilePath::from_abs_str("/file").unwrap(),
                permissions: AgentFilePermissions::ReadOnly,
            },
        }];
        let manager = IfsFileManager::new(reqwest::Client::new());
        for _ in 0..2 {
            assert!(
                manager
                    .collect_file_hashes("component", &files)
                    .await
                    .is_err()
            );
        }
        let hashes = manager.collect_file_hashes("component", &files).await?;
        assert_eq!(hashes[0].hash, blake3::hash(b"hello world!"));
        assert_eq!(manager.into_file_sizes(), BTreeMap::from([(source, 12)]));
        server.await?;
        Ok(())
    }

    #[test]
    async fn duplicate_sources_are_written_to_the_archive_once() {
        let temp_dir = tempfile::tempdir().unwrap();
        let source = temp_dir.path().join("shared file.txt");
        std::fs::write(&source, "shared").unwrap();
        let files = vec![
            local_file(&source, "/first.txt"),
            local_file(&source, "/second.txt"),
        ];

        let manager = IfsFileManager::new(reqwest::Client::new());
        let archive = manager.build_files_archive(&files).await.unwrap();
        let file = tokio::fs::File::open(&archive.archive_path).await.unwrap();
        let reader = ZipFileReader::with_tokio(BufReader::new(file))
            .await
            .unwrap();

        assert_eq!(reader.file().entries().len(), 1);
    }
}
