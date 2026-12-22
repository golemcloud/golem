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

use super::ErasedReplayableStream;
use crate::storage::blob::{
    BLOB_STREAM_CHUNK_SIZE, BlobListCursor, BlobListPage, BlobMetadata, BlobRangeStream,
    BlobRefusal, BlobRefusedError, BlobStorageBackend, BlobStorageNamespace, ExistsResult,
    ListedBlob, NormalizedBlobPath, PutIfAbsent, blob_positions, validate_range,
};
use anyhow::{Context, Error, anyhow};
use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use golem_common::model::Timestamp;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio_stream::StreamExt;

use platform::staged_put_file;

/// Keeps blobs as files below a root directory.
///
/// Each name of a path is a directory on disk, and the last name of the path of a blob is a file
/// in the directory of the names before it (`encoded_name`). A blob and a directory at one path so
/// have two entries on disk, and a blob can be below another blob. A directory that `create_dir`
/// made holds the file [`CREATED_MARKER`]; a directory that only holds blobs has no such file. A
/// delete removes each directory that it leaves empty (`prune_empty_directories`).
#[derive(Debug)]
pub struct FileSystemBlobStorage {
    root: PathBuf,
    /// A gate that each blocking write and delete passes right before its last check of the drop
    /// flag, so that a test can hold the write there.
    #[cfg(test)]
    before_commit: Option<CommitGate>,
    /// A hook that each whole and partial read runs right after its metadata check, so that a
    /// test can remove the blob there.
    #[cfg(test)]
    after_metadata: Option<CommitGate>,
}

impl FileSystemBlobStorage {
    pub async fn new(root: &Path) -> Result<Self, Error> {
        if tokio::fs::metadata(root).await.is_err() {
            tokio::fs::create_dir_all(root)
                .await
                .map_err(|err| anyhow!("Failed to create local blob storage: {err}"))?
        }
        let canonical = tokio::fs::canonicalize(root).await?;

        let compilation_cache = canonical.join("compilation_cache");

        if tokio::fs::metadata(&compilation_cache).await.is_err() {
            tokio::fs::create_dir_all(&compilation_cache)
                .await
                .context("Failed to create compilation_cache directory")?;
        }

        let custom_data = canonical.join("custom_data");

        if tokio::fs::metadata(&custom_data).await.is_err() {
            tokio::fs::create_dir_all(&custom_data)
                .await
                .context("Failed to create custom_data directory")?;
        }

        // An old file of the staging directory that cannot be removed only takes space, so the
        // storage starts and logs it.
        let staging = canonical.join(STAGING_DIRECTORY);
        if let Err(error) =
            filesystem_work(move || remove_old_staging_files(&staging, SystemTime::now())).await?
        {
            tracing::warn!(
                error = %error,
                "Failed to remove old files of the staging directory of the blob storage"
            );
        }

        Ok(Self {
            root: canonical,
            #[cfg(test)]
            before_commit: None,
            #[cfg(test)]
            after_metadata: None,
        })
    }

    /// Attaches synchronously to an already-prepared blob storage root.
    ///
    /// Unlike [`Self::new`], this constructor:
    /// - does **not** create the root, `compilation_cache`, or `custom_data`
    ///   subdirectories (the caller is responsible for providing a fully
    ///   prepared root);
    /// - uses synchronous `std::fs::canonicalize` so it can be called from
    ///   non-async contexts.
    ///
    /// Intended for test-only "attach to a parent-prepared filesystem"
    /// flows such as the worker-side reconstruction of test fixture
    /// clusters in the test-r `Hosted` scope.
    pub fn attach_existing(root: &Path) -> Result<Self, Error> {
        let canonical = std::fs::canonicalize(root)
            .map_err(|err| anyhow!("Failed to canonicalize blob storage root: {err}"))?;
        Ok(Self {
            root: canonical,
            #[cfg(test)]
            before_commit: None,
            #[cfg(test)]
            after_metadata: None,
        })
    }

    /// Runs the hook of a test after the metadata check of a read. Production code has no hook.
    fn after_metadata(&self) {
        #[cfg(test)]
        if let Some(hook) = &self.after_metadata {
            (hook.0)();
        }
    }

    /// Gives the directory of the namespace, which holds the blobs of the namespace.
    fn namespace_path(&self, namespace: &BlobStorageNamespace) -> PathBuf {
        let mut result = self.root.clone();
        result.extend(super::namespace_segments(namespace));
        result
    }

    /// Gives the directory of `path` in the namespace: the directory of the namespace and each
    /// name of the path encoded as a directory (`encoded_name`). A root path gives the directory of
    /// the namespace.
    fn directory_of(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<PathBuf, Error> {
        Ok(path
            .names()?
            .flat_map(|name| encoded_name(name, PathEntry::Directory))
            .fold(self.namespace_path(namespace), pushed))
    }

    /// Gives the file of the blob at `path` in the namespace: the directory of the names before
    /// the last name, and the last name encoded as a blob (`encoded_name`). A root path names no
    /// blob and gives [`BlobNameError::NoName`](crate::storage::blob::BlobNameError::NoName).
    fn blob_of(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<PathBuf, Error> {
        path.reject_root()?;
        let mut names = path.names()?.collect::<Vec<_>>();
        let last = names.pop().unwrap_or_default();
        Ok(names
            .into_iter()
            .flat_map(|name| encoded_name(name, PathEntry::Directory))
            .chain(encoded_name(last, PathEntry::Blob))
            .fold(self.namespace_path(namespace), pushed))
    }

    /// Gives the marker file of the directory that `create_dir` made at `path` in the namespace.
    fn marker_of(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<PathBuf, Error> {
        Ok(self.directory_of(namespace, path)?.join(CREATED_MARKER))
    }

    fn ensure_path_is_inside_root(&self, path: &Path) -> Result<(), Error> {
        if !path.starts_with(&self.root) {
            Err(anyhow!("Path {path:?} is not within: {:?}", self.root))
        } else {
            Ok(())
        }
    }

    /// Runs `work` on a blocking thread with a [`Commit`] whose drop flag this call sets when it is
    /// dropped. So a queued `work` that starts after the drop, or that reaches its last check after
    /// it, gives up.
    async fn unless_dropped<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Commit) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, Error> {
        let dropped = SetOnDrop(Arc::new(AtomicBool::new(false)));
        let commit = Commit {
            dropped: dropped.0.clone(),
            #[cfg(test)]
            gate: self.before_commit.clone(),
        };
        Ok(filesystem_work(move || work(&commit)).await??)
    }
}

/// On multithreaded runtimes, submits blocking filesystem work from a runtime task so new
/// blocking workers do not inherit the polling thread's scheduling priority. Current-thread
/// runtimes submit directly because `Handle::block_on` does not drive their scheduler.
/// Dropping this future detaches the work; callers that must stop a commit keep their drop flag
/// outside this task.
async fn filesystem_work<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::CurrentThread
    {
        tokio::task::spawn_blocking(work).await
    } else {
        tokio::spawn(async move { tokio::task::spawn_blocking(work).await }).await?
    }
}

/// Sets its flag when it is dropped.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// What a blocking write shares with its async call.
struct Commit {
    /// True after the async call was dropped.
    dropped: Arc<AtomicBool>,
    #[cfg(test)]
    gate: Option<CommitGate>,
}

impl Commit {
    /// Gives an error of the kind [`ErrorKind::Interrupted`] when the async call was dropped.
    fn go_on(&self) -> std::io::Result<()> {
        if self.dropped.load(Ordering::Acquire) {
            Err(std::io::Error::new(
                ErrorKind::Interrupted,
                "the call of the write was dropped",
            ))
        } else {
            Ok(())
        }
    }

    /// The last check before the step that makes the write visible.
    fn before_commit(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(gate) = &self.gate {
            (gate.0)();
        }
        self.go_on()
    }
}

/// A test gate of [`Commit::before_commit`].
#[cfg(test)]
#[derive(Clone)]
struct CommitGate(Arc<dyn Fn() + Send + Sync>);

#[cfg(test)]
impl std::fmt::Debug for CommitGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommitGate")
    }
}

#[async_trait]
impl BlobStorageBackend for FileSystemBlobStorage {
    async fn reserve_archive_chunk_once_at(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        reservation: &[u8],
    ) -> Result<String, Error> {
        let outcome = self
            .put_raw_if_absent_at(
                "oplog_archive",
                "reserve",
                namespace.clone(),
                path,
                reservation,
            )
            .await?;
        anyhow::ensure!(
            outcome == PutIfAbsent::Written,
            "Archive chunk key already exists"
        );
        Ok(hex::encode(reservation))
    }

    async fn replace_archive_chunk_reservation_at(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        validator: &str,
        chunk: &[u8],
    ) -> Result<bool, Error> {
        let target = self.blob_of(namespace, path)?;
        self.ensure_path_is_inside_root(&target)?;
        let root = self.root.clone();
        let reservation = hex::decode(validator)?;
        let chunk: Box<[u8]> = Box::from(chunk);
        self.unless_dropped(move |commit| {
            commit.go_on()?;
            let staging = root.join(STAGING_DIRECTORY);
            std::fs::create_dir_all(&staging)?;
            let mut staged = staged_put_file(&staging)?;
            staged.write_all(&chunk)?;
            staged.as_file().sync_all()?;

            let _lock = lock_archive_chunks(&root)?;
            let Some(file) = absent_on_not_found(std::fs::File::open(&target))? else {
                return Ok(false);
            };
            let mut actual = Vec::new();
            file.take(reservation.len() as u64 + 1)
                .read_to_end(&mut actual)?;
            if actual != reservation {
                return Ok(false);
            }
            commit.before_commit()?;
            staged.persist(&target).map_err(|error| error.error)?;
            #[cfg(unix)]
            for dir in target.ancestors().skip(1) {
                std::fs::File::open(dir)?.sync_all()?;
                if dir == root {
                    break;
                }
            }
            Ok(true)
        })
        .await
    }

    /// The validator of a local backend is the hex form of the bytes it compares.
    async fn get_archive_chunk_at(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<(Vec<u8>, String)>, Error> {
        Ok(self
            .get_raw_at("oplog_archive", "read_chunk", namespace.clone(), path)
            .await?
            .map(|bytes| {
                let validator = hex::encode(&bytes);
                (bytes, validator)
            }))
    }

    async fn create_published_staging_file(&self) -> Result<tempfile::NamedTempFile, Error> {
        let staging = self.root.join(STAGING_DIRECTORY);
        Ok(tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&staging)?;
            staged_put_file(&staging)
        })
        .await??)
    }

    async fn put_published_file_if_absent_at(
        &self,
        path: &NormalizedBlobPath<'_>,
        staged: tempfile::NamedTempFile,
    ) -> Result<PutIfAbsent, Error> {
        let target = self.blob_of(&BlobStorageNamespace::PublishedBlobs, path)?;
        self.ensure_path_is_inside_root(&target)?;
        #[cfg(unix)]
        let root = self.root.clone();
        self.unless_dropped(move |commit| {
            commit.go_on()?;
            staged.as_file().sync_all()?;
            let result = match persist_in_directory_of(commit, staged, &target, |file| {
                file.persist_noclobber(&target)
            }) {
                Ok(_) => PutIfAbsent::Written,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    PutIfAbsent::AlreadyExists
                }
                Err(error) => return Err(error),
            };
            // A concurrent writer can see the file before its directory is synced. Sync the
            // directory chain on both outcomes before a version can refer to the blob.
            #[cfg(unix)]
            for directory in target.ancestors().skip(1) {
                std::fs::File::open(directory)?.sync_all()?;
                if directory == root {
                    break;
                }
            }
            Ok(result)
        })
        .await
    }

    async fn get_raw_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;

        if read_metadata(&full_path).await?.is_some() {
            self.after_metadata();
            absent_on_not_found(filesystem_work(move || std::fs::read(&full_path)).await?)
                .map_err(read_error)
        } else {
            Ok(None)
        }
    }

    async fn get_stream_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BoxStream<'static, Result<Bytes, Error>>>, Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;

        if read_metadata(&full_path).await?.is_some() {
            let file = tokio::fs::File::open(&full_path)
                .await
                .map_err(read_error)?;
            let stream = tokio_util::io::ReaderStream::new(file);
            Ok(Some(Box::pin(stream.map_err(|err| err.into()))))
        } else {
            Ok(None)
        }
    }

    async fn get_range_stream_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        offset: u64,
        length: u64,
    ) -> Result<Option<BlobRangeStream>, Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;
        let mut file = match tokio::fs::File::open(full_path).await {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(read_error(error)),
        };
        let metadata = file.metadata().await?;
        anyhow::ensure!(metadata.is_file(), "Blob is not a regular file");
        let total_size = metadata.len();
        validate_range(offset, length, total_size)?;
        tokio::io::AsyncSeekExt::seek(&mut file, SeekFrom::Start(offset)).await?;
        let stream = tokio_util::io::ReaderStream::with_capacity(
            tokio::io::AsyncReadExt::take(file, length),
            BLOB_STREAM_CHUNK_SIZE,
        );
        Ok(Some(BlobRangeStream {
            total_size,
            stream: Box::pin(stream.map_err(Error::from)),
        }))
    }

    /// Reads only the bytes of the range from the file. The rules of the trait apply. A path
    /// that has no metadata has no blob, as for `get_raw`.
    async fn get_raw_slice_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        start: u64,
        end: u64,
    ) -> Result<Option<Vec<u8>>, Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;

        if read_metadata(&full_path).await?.is_none() {
            return Ok(None);
        }
        self.after_metadata();
        filesystem_work(move || {
            let Some(mut file) =
                absent_on_not_found(std::fs::File::open(&full_path)).map_err(read_error)?
            else {
                return Ok(None);
            };
            // The length comes from the open file, so a change of the path after the open does not
            // change it.
            let metadata = file.metadata()?;
            let positions = blob_positions(usize::try_from(metadata.len())?, start, end)?;
            let mut bytes = vec![0; positions.end() - positions.start() + 1];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut bytes)?;
            Ok(Some(bytes))
        })
        .await?
    }

    async fn get_metadata_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BlobMetadata>, Error> {
        let blob = self.blob_of(&namespace, path)?;
        let marker = self.marker_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&blob)?;
        self.ensure_path_is_inside_root(&marker)?;

        // A blob wins over the directory that `create_dir` made at the same path, whose marker
        // is an empty file and so gives a size of zero.
        let found = match read_metadata(&blob).await? {
            Some(metadata) => Some(metadata),
            None => read_metadata(&marker).await?,
        };
        found
            .map(|metadata| {
                let last_modified_at = metadata
                    .modified()?
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_millis() as u64;
                Ok(BlobMetadata {
                    last_modified_at: Timestamp::from(last_modified_at),
                    size: metadata.len(),
                })
            })
            .transpose()
    }

    async fn put_raw_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<(), Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;

        if matches!(namespace, BlobStorageNamespace::FilesystemSnapshots { .. }) {
            let staging = self.root.join(STAGING_DIRECTORY);
            let data: Box<[u8]> = Box::from(data);
            return self
                .unless_dropped(move |commit| write_staged(commit, &staging, &full_path, &data))
                .await;
        }

        let data: Box<[u8]> = Box::from(data);
        Ok(filesystem_work(move || {
            in_directory_of(&full_path, || std::fs::write(&full_path, &data))
        })
        .await??)
    }

    async fn put_raw_if_absent_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<PutIfAbsent, Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;
        let staging = self.root.join(STAGING_DIRECTORY);
        let data: Box<[u8]> = Box::from(data);

        self.unless_dropped(move |commit| write_if_absent(commit, &staging, &full_path, &data))
            .await
    }

    async fn put_stream_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        stream: &dyn ErasedReplayableStream<Item = Result<Vec<u8>, Error>, Error = Error>,
    ) -> Result<(), Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;

        let file = tokio::fs::File::from_std(
            filesystem_work(move || {
                in_directory_of(&full_path, || std::fs::File::create(&full_path))
            })
            .await??,
        );

        let mut writer = tokio::io::BufWriter::new(file);

        let mut stream = stream.make_stream_erased().await?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            writer.write_all(&chunk).await?;
        }

        writer.flush().await?;
        Ok(())
    }

    async fn delete_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        let full_path = self.blob_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;
        let namespace_root = self.namespace_path(&namespace);

        if matches!(namespace, BlobStorageNamespace::CompressedOplog { .. }) {
            let root = self.root.clone();
            return self
                .unless_dropped(move |commit| {
                    let _lock = lock_archive_chunks(&root)?;
                    remove_unless_dropped(commit, &full_path, &namespace_root)
                })
                .await;
        }

        if matches!(namespace, BlobStorageNamespace::FilesystemSnapshots { .. }) {
            return self
                .unless_dropped(move |commit| {
                    remove_unless_dropped(commit, &full_path, &namespace_root)
                })
                .await;
        }

        Ok(filesystem_work(move || remove_blob(&full_path, &namespace_root)).await??)
    }

    async fn create_dir_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        let marker = self.marker_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&marker)?;

        Ok(filesystem_work(move || mark_created(&marker)).await??)
    }

    async fn list_dir_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Vec<PathBuf>, Error> {
        let namespace_root = self.namespace_path(&namespace);
        let full_path = self.directory_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;

        Ok(
            filesystem_work(move || list_names_in(&full_path, &namespace_root))
                .await?
                .map_err(read_error)?,
        )
    }

    async fn list_blobs_below_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Box<[ListedBlob]>, Error> {
        let namespace_root = self.namespace_path(&namespace);
        let full_path = self.directory_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;

        Ok(
            filesystem_work(move || list_files_below(&full_path, &namespace_root))
                .await?
                .map_err(read_error)?,
        )
    }

    async fn list_page_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        prefix: &NormalizedBlobPath<'_>,
        start_after: Option<&BlobListCursor>,
        max_keys: u32,
    ) -> Result<BlobListPage, Error> {
        let directory = self.directory_of(&namespace, prefix)?;
        self.ensure_path_is_inside_root(&directory)?;
        let key_prefix = if prefix.is_root() {
            String::new()
        } else {
            format!("{}/", prefix.text()?)
        };
        let after = start_after.map(|cursor| cursor.0.clone());
        // One blob more than the page tells whether a next page exists.
        let limit = max_keys as usize + 1;
        let blobs = filesystem_work(move || {
            let mut listed = Vec::new();
            add_page(
                &directory,
                &key_prefix,
                after.as_deref(),
                limit,
                &mut listed,
            )?;
            Ok::<_, std::io::Error>(listed)
        })
        .await?
        .map_err(read_error)?;
        BlobListPage::from_sorted_blobs(blobs, max_keys)
    }

    async fn delete_dir_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<u64>, Error> {
        let full_path = self.directory_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&full_path)?;
        let namespace_root = self.namespace_path(&namespace);

        if matches!(namespace, BlobStorageNamespace::CompressedOplog { .. }) {
            let root = self.root.clone();
            return self
                .unless_dropped(move |commit| {
                    let _lock = lock_archive_chunks(&root)?;
                    commit.before_commit()?;
                    remove_directory(&full_path, &namespace_root)
                })
                .await;
        }

        Ok(filesystem_work(move || remove_directory(&full_path, &namespace_root)).await??)
    }

    async fn exists_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<ExistsResult, Error> {
        let blob = self.blob_of(&namespace, path)?;
        let directory = self.directory_of(&namespace, path)?;
        self.ensure_path_is_inside_root(&blob)?;
        self.ensure_path_is_inside_root(&directory)?;

        if read_metadata(&blob).await?.is_some() {
            Ok(ExistsResult::File)
        } else if filesystem_work(move || holds_an_entry(&directory))
            .await?
            .map_err(read_error)?
        {
            Ok(ExistsResult::Directory)
        } else {
            Ok(ExistsResult::DoesNotExist)
        }
    }

    /// Copies the file. The source is opened first, so a source with no file gives false and
    /// writes nothing, and an error of the target is never read as a missing source. The bytes go
    /// to a new file in the staging directory of the root, which then gets the name of the target
    /// in one step, as `put_raw_if_absent_at` writes. So a reader sees the whole target or the
    /// one before. As `put_raw_at` does, the copy makes the directory of the target when it is not
    /// there.
    async fn copy_between_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        from_namespace: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_namespace: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> Result<bool, Error> {
        let from_full_path = self.blob_of(&from_namespace, from)?;
        let to_full_path = self.blob_of(&to_namespace, to)?;
        self.ensure_path_is_inside_root(&from_full_path)?;
        self.ensure_path_is_inside_root(&to_full_path)?;
        let staging = self.root.join(STAGING_DIRECTORY);

        self.unless_dropped(move |commit| {
            copy_staged(commit, &from_full_path, &staging, &to_full_path)
        })
        .await
    }
}

/// The directory at the storage root that holds the bytes of a `put_raw_if_absent` call, of a
/// copy, and of a `put_raw` call in the filesystem snapshot namespace, while the call writes them.
///
/// The directory is outside the directory of every namespace, so no listing shows a blob that is
/// only partly written. A process that stops during a write can leave a file in it, and no
/// namespace sees that file. `FileSystemBlobStorage::new` removes such a file when it is older than
/// [`STAGING_FILE_AGE`].
const STAGING_DIRECTORY: &str = ".staging";

/// The age after which `FileSystemBlobStorage::new` removes a file of the staging directory.
///
/// Services that share a root can have writes in flight, so a younger file can belong to a write
/// that still runs.
const STAGING_FILE_AGE: Duration = Duration::from_secs(60 * 60);

/// Tells if a file of the staging directory that was last changed at `modified` is old enough at
/// `now` to remove.
fn staging_file_is_old(modified: SystemTime, now: SystemTime) -> bool {
    now.duration_since(modified)
        .is_ok_and(|age| age > STAGING_FILE_AGE)
}

/// Removes each file of `staging` that [`staging_file_is_old`] finds old. A `staging` that does not
/// exist holds nothing, and a file that another process removed first is not an error. A file that
/// cannot be removed does not stop the removal of the other files; the call then gives the first
/// error.
fn remove_old_staging_files(staging: &Path, now: SystemTime) -> std::io::Result<()> {
    let Some(entries) = absent_on_not_found(std::fs::read_dir(staging))? else {
        return Ok(());
    };
    first_error(entries.map(|entry| {
        let Some(entry) = listed_entry(entry)? else {
            return Ok(());
        };
        let Some(metadata) = listed_entry(entry.metadata())? else {
            return Ok(());
        };
        if metadata.is_file() && staging_file_is_old(metadata.modified()?, now) {
            absent_on_not_found(std::fs::remove_file(entry.path())).map(|_| ())
        } else {
            Ok(())
        }
    }))
}

/// Runs each step of `steps`, also after a step failed, and gives the first error.
fn first_error(steps: impl Iterator<Item = std::io::Result<()>>) -> std::io::Result<()> {
    // The fold consumes every step, so each one runs, and it keeps only the first error. A
    // `try_fold` would stop at the first error and skip the steps after it.
    steps
        .fold(None, |first: Option<std::io::Error>, step| {
            first.or(step.err())
        })
        .map_or(Ok(()), Err)
}

/// Gives the error of a read that failed with `error`. A read that the permissions of the blob root
/// refuse (`PermissionDenied`) gets a [`BlobRefusedError`] as its context: only an operator can
/// change those permissions.
fn read_error(error: std::io::Error) -> Error {
    let refused = error.kind() == ErrorKind::PermissionDenied;
    let error = Error::new(error);
    if refused {
        error.context(BlobRefusedError {
            refusal: BlobRefusal::AccessDenied,
        })
    } else {
        error
    }
}

/// Gives the metadata of the entry at `path`, or `None` when the path has no entry that the read
/// can see. A path that the permissions of the blob root hide gives the error of [`read_error`],
/// because an entry can be there.
async fn read_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, Error> {
    let path = path.to_path_buf();
    match filesystem_work(move || std::fs::metadata(path)).await? {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Err(read_error(error)),
        Err(_) => Ok(None),
    }
}

/// Gives `None` for a read that found nothing at its path, which a remove of the path after its
/// metadata was read causes.
fn absent_on_not_found<T>(read: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match read {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Gives `None` for a part of a listing that a change during the listing took away: an entry, its
/// kind, its metadata or the listing of a directory below it. A remove gives `NotFound`, and a
/// directory that a write replaced with a file gives `NotADirectory`. Every other error stays.
fn listed_entry<T>(found: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match found {
        Err(error) if error.kind() == ErrorKind::NotADirectory => Ok(None),
        found => absent_on_not_found(found),
    }
}

/// Writes `data` as the file at `target`, over the file that was there.
///
/// The bytes go to a new file in `staging` first. Then the file gets the name `target` in one step.
/// So a reader sees the whole new file or the one before. The new file gets the mode that
/// `File::create` gives. A `commit` whose call was dropped before the write started makes nothing,
/// and one that was dropped later stops the write before the step (`persist_in_directory_of`).
fn write_staged(
    commit: &Commit,
    staging: &Path,
    target: &Path,
    data: &[u8],
) -> std::io::Result<()> {
    commit.go_on()?;
    std::fs::create_dir_all(staging)?;
    let mut file = staged_put_file(staging)?;
    file.write_all(data)?;
    persist_in_directory_of(commit, file, target, |file| {
        file.persist(target).map(|_| ())
    })
}

// The lock file is never removed. Replacement and deletion must agree on the same lock even
// when the target is absent or has been renamed. Only the final namespace mutation holds it.
fn lock_archive_chunks(root: &Path) -> std::io::Result<std::fs::File> {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".archive-chunks.lock"))?;
    lock.lock()?;
    Ok(lock)
}

#[cfg(unix)]
mod platform {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// The mode that a staged `put_raw` file gets before the process umask, as `File::create` gives.
    const STAGED_PUT_MODE: u32 = 0o666;

    /// A new file in `staging` with the mode of [`STAGED_PUT_MODE`], which the umask then masks.
    pub(super) fn staged_put_file(staging: &Path) -> std::io::Result<tempfile::NamedTempFile> {
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(STAGED_PUT_MODE))
            .tempfile_in(staging)
    }
}

#[cfg(not(unix))]
mod platform {
    use std::path::Path;

    /// A new file in `staging`.
    pub(super) fn staged_put_file(staging: &Path) -> std::io::Result<tempfile::NamedTempFile> {
        tempfile::NamedTempFile::new_in(staging)
    }
}

/// Removes the file at `target`, as [`remove_blob`] does. A `commit` whose call was dropped stops
/// the remove.
fn remove_unless_dropped(commit: &Commit, target: &Path, root: &Path) -> std::io::Result<()> {
    commit.go_on()?;
    commit.before_commit()?;
    remove_blob(target, root)
}

/// Removes the file of a blob at `target`, and then each directory above it, below `root`, that
/// the remove left empty (`prune_empty_directories`). A `target` with no file changes nothing.
fn remove_blob(target: &Path, root: &Path) -> std::io::Result<()> {
    absent_on_not_found(std::fs::remove_file(target))?;
    if let Some(directory) = target.parent() {
        prune_empty_directories(directory, root);
    }
    Ok(())
}

/// Removes `directory` and each directory above it, below `root`, while the directory is empty.
///
/// An empty directory holds no blob and no marker of `create_dir`, so it is no entry of the
/// storage and the remove changes no answer. It only keeps a check of a directory from reading
/// the directories of blobs that are gone. A directory that is not empty, or not there, ends the
/// remove, and so does any other error, because an empty directory that stays only takes space.
/// A write that makes a directory that this remove takes away makes it again
/// (`in_directory_of`).
fn prune_empty_directories(directory: &Path, root: &Path) {
    let mut directory = Some(directory);
    while let Some(empty) =
        directory.filter(|directory| *directory != root && directory.starts_with(root))
    {
        if std::fs::remove_dir(empty).is_err() {
            break;
        }
        directory = empty.parent();
    }
}

/// The number of times that a write makes the directory of its file before it gives the error of
/// a directory that is not there (`in_directory_of`).
const DIRECTORY_ATTEMPTS: usize = 8;

/// Makes the directory of `target` and runs `place`, which puts a file at `target`.
///
/// A remove of an empty directory (`prune_empty_directories`) can take the directory away between
/// the two steps, and `place` then gives [`ErrorKind::NotFound`]. It can also take away a
/// directory above it while the call makes the directory, and the make then gives that error. The
/// call then makes the directory again and runs `place` again, at most [`DIRECTORY_ATTEMPTS`]
/// times in all.
fn in_directory_of<T>(
    target: &Path,
    place: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    directory_attempts(
        target,
        |directory| std::fs::create_dir_all(directory),
        place,
    )
}

/// Runs `make` on the directory of `target` and then `place`, as `in_directory_of` does.
fn directory_attempts<T>(
    target: &Path,
    mut make: impl FnMut(&Path) -> std::io::Result<()>,
    mut place: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut attempt = 1;
    loop {
        let placed = match target.parent() {
            Some(parent) => make(parent).and_then(|()| place()),
            None => place(),
        };
        match placed {
            Err(error) if error.kind() == ErrorKind::NotFound && attempt < DIRECTORY_ATTEMPTS => {
                attempt += 1;
            }
            placed => return placed,
        }
    }
}

/// Gives the staged `file` the name `target` with `persist`, in the directory of `target`
/// (`in_directory_of`). Each attempt makes the directory and then passes the last check of
/// `commit` (`Commit::before_commit`) right before `persist`, so a call that was dropped while the
/// write made the directory stops the write.
fn persist_in_directory_of<T>(
    commit: &Commit,
    file: tempfile::NamedTempFile,
    target: &Path,
    persist: impl Fn(tempfile::NamedTempFile) -> Result<T, tempfile::PersistError>,
) -> std::io::Result<T> {
    persist_with(
        commit,
        file,
        target,
        |directory| std::fs::create_dir_all(directory),
        persist,
    )
}

/// Runs `make` on the directory of `target` and then `persist`, as `persist_in_directory_of`
/// does.
fn persist_with<T>(
    commit: &Commit,
    file: tempfile::NamedTempFile,
    target: &Path,
    make: impl FnMut(&Path) -> std::io::Result<()>,
    persist: impl Fn(tempfile::NamedTempFile) -> Result<T, tempfile::PersistError>,
) -> std::io::Result<T> {
    let mut staged = Some(file);
    directory_attempts(target, make, || {
        commit.before_commit()?;
        let file = staged
            .take()
            .ok_or_else(|| std::io::Error::other("the staged file is gone"))?;
        persist(file).map_err(|error| {
            staged = Some(error.file);
            error.error
        })
    })
}

/// Writes `data` as the file at `target` when `target` has no file.
///
/// The bytes go to a new file in `staging` first. Then the file gets the name `target` in one step.
/// That step refuses a name that exists. So a reader sees the whole file or no file. Of two calls
/// for one `target`, only one gives `Written`. The file in `staging` goes away when the step fails.
/// A `commit` whose call was dropped before the write started makes nothing, and one that was
/// dropped later stops the write before the step (`persist_in_directory_of`).
fn write_if_absent(
    commit: &Commit,
    staging: &Path,
    target: &Path,
    data: &[u8],
) -> std::io::Result<PutIfAbsent> {
    commit.go_on()?;
    std::fs::create_dir_all(staging)?;
    let mut file = tempfile::NamedTempFile::new_in(staging)?;
    file.write_all(data)?;
    match persist_in_directory_of(commit, file, target, |file| file.persist_noclobber(target)) {
        Ok(_) => Ok(PutIfAbsent::Written),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(PutIfAbsent::AlreadyExists)
        }
        Err(error) => Err(error),
    }
}

/// Tells whether an error of the open of the source of a copy means that the source has no file:
/// no entry at the path, or a path below a file.
fn no_source_file(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Copies the file at `source` to `target` through a new file in `staging`, and gives false when
/// `source` has no file: no entry, a directory, or a path below a file. The source is opened and
/// checked before anything is written. The new file gets the permissions of the source before it
/// gets the name `target`; when it cannot get them, the copy fails and names no file. A `commit`
/// whose call was dropped before the copy started makes nothing, and one that was dropped later
/// stops the copy before the step that names the target (`persist_in_directory_of`).
fn copy_staged(
    commit: &Commit,
    source: &Path,
    staging: &Path,
    target: &Path,
) -> std::io::Result<bool> {
    commit.go_on()?;
    let mut source = match std::fs::File::open(source) {
        Ok(source) => source,
        Err(error) if no_source_file(error.kind()) => return Ok(false),
        Err(error) => return Err(error),
    };
    let metadata = source.metadata()?;
    if !metadata.is_file() {
        return Ok(false);
    }
    std::fs::create_dir_all(staging)?;
    let mut staged = tempfile::NamedTempFile::new_in(staging)?;
    // A copy between two `File`s lets the standard library use the copy of the kernel.
    std::io::copy(&mut source, staged.as_file_mut())?;
    staged.as_file().set_permissions(metadata.permissions())?;
    persist_in_directory_of(commit, staged, target, |file| {
        file.persist(target).map(|_| ())
    })?;
    Ok(true)
}

/// Lists each blob file below `directory`, with its blob path below `root`, the directory of its
/// namespace, and its size.
///
/// A `directory` that does not exist, or that is not a directory, gives an empty list.
fn list_files_below(directory: &Path, root: &Path) -> std::io::Result<Box<[ListedBlob]>> {
    match std::fs::read_dir(directory) {
        Ok(entries) => add_files(entries, root, Vec::new()).map(Vec::into_boxed_slice),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Box::default())
        }
        Err(err) => Err(err),
    }
}

/// Adds each blob file below the entries of a directory to `listed`, and gives the list back. A
/// blob file is a regular file whose name has the marker [`BLOB_PART`], so the marker of a
/// directory that `create_dir` made is not in the list.
///
/// The walk does not follow symlinks, and symlinks are not in the list. An entry that a remove
/// takes away, or that a write gives another kind, during the walk can be absent from the list,
/// the walk goes on, and a directory is never in the list.
fn add_files(
    mut entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
    root: &Path,
    listed: Vec<ListedBlob>,
) -> std::io::Result<Vec<ListedBlob>> {
    entries.try_fold(listed, |mut listed, entry| {
        let Some(entry) = listed_entry(entry)? else {
            return Ok(listed);
        };
        let Some(file_type) = listed_entry(entry.file_type())? else {
            return Ok(listed);
        };
        if file_type.is_dir() {
            match listed_entry(std::fs::read_dir(entry.path()))? {
                Some(below) => add_files(below, root, listed),
                None => Ok(listed),
            }
        } else if file_type.is_file()
            && entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(BLOB_PART.as_bytes())
        {
            // The kind of the entry can be older than the entry, so a directory that a write put
            // at the path of the file is left out by its metadata.
            let Some(metadata) = listed_entry(entry.metadata())?.filter(|found| found.is_file())
            else {
                return Ok(listed);
            };
            listed.push(ListedBlob {
                path: blob_path_of(&entry.path(), root)?.into_boxed_path(),
                size: metadata.len(),
            });
            Ok(listed)
        } else {
            Ok(listed)
        }
    })
}

/// One name in a directory on disk: the file of a blob, or the directory of the name.
enum PageItem {
    /// The file of the blob with the key `key`.
    Blob { key: String, path: PathBuf },
    /// The directory whose blobs have keys that start with `prefix`, which ends with `/`.
    Directory { prefix: String, path: PathBuf },
}

impl PageItem {
    /// The text that puts the item in key order. Every key below a directory starts with its
    /// prefix, and the keys with one prefix are next to each other in key order, so a directory
    /// takes the place of its prefix. A name has no `/`, so no blob key starts with the prefix
    /// of a directory.
    fn order(&self) -> &str {
        match self {
            PageItem::Blob { key, .. } => key,
            PageItem::Directory { prefix, .. } => prefix,
        }
    }
}

/// Adds to `listed` the blobs below `directory` whose keys come after `after`, in key order, until
/// `listed` holds `limit` blobs. `key_prefix` is the text that every key below `directory` starts
/// with: empty for the directory of the namespace, or the key of the directory and a `/`.
///
/// The names on disk are hex with a marker (`encoded_name`), so the order on disk is not the key
/// order. The walk reads the names of each directory that it enters and sorts them by their keys.
/// It does not enter a directory whose keys all come before `after`, and it stops at the limit, so
/// a page reads the directories on the way to its blobs, not the whole namespace.
fn add_page(
    directory: &Path,
    key_prefix: &str,
    after: Option<&str>,
    limit: usize,
    listed: &mut Vec<ListedBlob>,
) -> std::io::Result<()> {
    let mut items = Vec::new();
    add_page_items(directory, key_prefix, "", &mut items)?;
    items.sort_unstable_by(|a, b| a.order().cmp(b.order()));
    for item in items {
        if listed.len() >= limit {
            break;
        }
        match item {
            PageItem::Blob { key, path } => {
                if after.is_some_and(|after| key.as_str() <= after) {
                    continue;
                }
                // A file that a remove took away, or that a write replaced with a directory,
                // after the read of its directory is not in the page.
                let Some(metadata) =
                    listed_entry(std::fs::symlink_metadata(&path))?.filter(|found| found.is_file())
                else {
                    continue;
                };
                listed.push(ListedBlob {
                    path: PathBuf::from(key).into_boxed_path(),
                    size: metadata.len(),
                });
            }
            PageItem::Directory { prefix, path } => {
                if after.is_some_and(|after| after > prefix.as_str() && !after.starts_with(&prefix))
                {
                    continue;
                }
                add_page(&path, &prefix, after, limit, listed)?;
            }
        }
    }
    Ok(())
}

/// Adds to `items` the names in `directory`. `hex` is the hex of the parts of a long name that the
/// directories of [`CONTINUED_PART`] above `directory` hold; the walk adds the names below such a
/// directory with its hex in front. A file name that `encoded_name` does not give, the marker of
/// `create_dir`, and an entry that a remove takes away are not names. A name whose hex is not
/// UTF-8 gives an error of the kind [`ErrorKind::InvalidData`], as `blob_path_of` does.
fn add_page_items(
    directory: &Path,
    key_prefix: &str,
    hex: &str,
    items: &mut Vec<PageItem>,
) -> std::io::Result<()> {
    let Some(entries) = listed_entry(std::fs::read_dir(directory))? else {
        return Ok(());
    };
    for entry in entries {
        let Some(entry) = listed_entry(entry)? else {
            continue;
        };
        let Some(file_type) = listed_entry(entry.file_type())? else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(kind) = part_kind(&file_name) else {
            continue;
        };
        let path = entry.path();
        let invalid = || {
            std::io::Error::new(
                ErrorKind::InvalidData,
                format!("the file {path:?} is not a file of the blob storage"),
            )
        };
        let part = file_name.to_str().ok_or_else(invalid)?;
        // Each marker has two bytes.
        let part_hex = format!("{hex}{}", &part[2..]);
        let name = || {
            hex::decode(&part_hex)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(invalid)
        };
        match kind {
            PartKind::Continued if file_type.is_dir() => {
                add_page_items(&path, key_prefix, &part_hex, items)?
            }
            PartKind::Directory if file_type.is_dir() => items.push(PageItem::Directory {
                prefix: format!("{key_prefix}{}/", name()?),
                path,
            }),
            PartKind::Blob if file_type.is_file() => items.push(PageItem::Blob {
                key: format!("{key_prefix}{}", name()?),
                path,
            }),
            _ => {}
        }
    }
    Ok(())
}

/// Lists the blobs in `directory`, the directory of a blob path, and each directory that
/// `create_dir` made below it, at any depth, with their blob paths below `root`, the directory of
/// the namespace. A path that is a blob and a directory is in the list one time.
///
/// A `directory` that does not exist holds nothing, because the directory of a namespace comes
/// into being with the first write below it. The parts of a long name (`encoded_name`) are one
/// entry. An entry that a remove takes away during the listing is not in the list.
fn list_names_in(directory: &Path, root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let Some(entries) = absent_on_not_found(std::fs::read_dir(directory))? else {
        return Ok(Vec::new());
    };
    let mut listed = add_names(entries, root, Vec::new())?;
    listed.sort();
    listed.dedup();
    Ok(listed)
}

/// Adds to `listed` the blob path of each blob of the entries of a directory, and of each directory
/// below them that `create_dir` made, and gives the list back. A directory of a part of a long name
/// is not an entry: the walk adds the entries below it.
fn add_names(
    mut entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
    root: &Path,
    listed: Vec<PathBuf>,
) -> std::io::Result<Vec<PathBuf>> {
    entries.try_fold(listed, |mut listed, entry| {
        let Some(entry) = listed_entry(entry)? else {
            return Ok(listed);
        };
        let path = entry.path();
        match part_kind(&entry.file_name()) {
            Some(PartKind::Blob) => {
                listed.push(blob_path_of(&path, root)?);
                Ok(listed)
            }
            Some(PartKind::Continued) => match listed_entry(std::fs::read_dir(&path))? {
                Some(below) => add_names(below, root, listed),
                None => Ok(listed),
            },
            Some(PartKind::Directory) => add_created_directories(&path, root, listed),
            None => Ok(listed),
        }
    })
}

/// Adds to `listed` the blob path of `directory` when `create_dir` made it, and of each directory
/// below it that `create_dir` made, at any depth, and gives the list back.
fn add_created_directories(
    directory: &Path,
    root: &Path,
    listed: Vec<PathBuf>,
) -> std::io::Result<Vec<PathBuf>> {
    let Some(mut entries) = listed_entry(std::fs::read_dir(directory))? else {
        return Ok(listed);
    };
    entries.try_fold(listed, |mut listed, entry| {
        let Some(entry) = listed_entry(entry)? else {
            return Ok(listed);
        };
        let name = entry.file_name();
        if name == CREATED_MARKER {
            listed.push(blob_path_of(directory, root)?);
            Ok(listed)
        } else if matches!(
            part_kind(&name),
            Some(PartKind::Continued | PartKind::Directory)
        ) {
            add_created_directories(&entry.path(), root, listed)
        } else {
            Ok(listed)
        }
    })
}

/// Tells if `directory` holds a blob or a directory that `create_dir` made, at any depth. A
/// `directory` that does not exist holds nothing, and so does a tree of empty directories, which a
/// remove of empty directories that failed can leave (`prune_empty_directories`). The walk ends at
/// the first entry that it finds.
fn holds_an_entry(directory: &Path) -> std::io::Result<bool> {
    let Some(entries) = listed_entry(std::fs::read_dir(directory))? else {
        return Ok(false);
    };
    for entry in entries {
        let Some(entry) = listed_entry(entry)? else {
            continue;
        };
        let name = entry.file_name();
        let found = match part_kind(&name) {
            Some(PartKind::Blob) => true,
            Some(PartKind::Continued | PartKind::Directory) => holds_an_entry(&entry.path())?,
            None => name == CREATED_MARKER,
        };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Removes `directory` and everything below it, and each directory above it, below `root`, that
/// the remove left empty (`prune_empty_directories`). Gives the sum of the sizes of the blobs below
/// `directory` when it held a blob or a directory that `create_dir` made (`holds_an_entry`). A
/// `directory` that does not exist gives `None`.
fn remove_directory(directory: &Path, root: &Path) -> std::io::Result<Option<u64>> {
    let bytes = if holds_an_entry(directory)? {
        Some(
            list_files_below(directory, root)?
                .iter()
                .map(|blob| blob.size)
                .sum(),
        )
    } else {
        None
    };
    absent_on_not_found(std::fs::remove_dir_all(directory))?;
    if let Some(parent) = directory.parent() {
        prune_empty_directories(parent, root);
    }
    Ok(bytes)
}

/// Makes the directory of `marker` and the marker in it, which tells that `create_dir` made the
/// directory. A marker that is there gets the time of this call.
fn mark_created(marker: &Path) -> std::io::Result<()> {
    in_directory_of(marker, || std::fs::File::create(marker))?.set_modified(SystemTime::now())
}

/// The file in the directory of a path that tells that `create_dir` made the directory. Its name
/// has no marker of a part, so no encoded name (`encoded_name`) is the same.
const CREATED_MARKER: &str = "created";

/// What a file name on disk holds of a name of a blob path (`encoded_name`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartKind {
    /// A part of a long name that more parts follow, which is a directory.
    Continued,
    /// The last part of a name of a directory, which is a directory.
    Directory,
    /// The last part of the name of a blob, which is a file.
    Blob,
}

/// Gives the kind of part of an encoded name that a file name on disk is, or `None` for a file
/// name that `encoded_name` does not give.
fn part_kind(name: &std::ffi::OsStr) -> Option<PartKind> {
    let name = name.as_encoded_bytes();
    [
        (CONTINUED_PART, PartKind::Continued),
        (DIRECTORY_PART, PartKind::Directory),
        (BLOB_PART, PartKind::Blob),
    ]
    .into_iter()
    .find(|(marker, _)| name.starts_with(marker.as_bytes()))
    .map(|(_, kind)| kind)
}

/// What the last name of a path names on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathEntry {
    /// The directory of the path.
    Directory,
    /// The file of the blob at the path.
    Blob,
}

/// Gives `path` with `part` pushed onto it.
fn pushed(mut path: PathBuf, part: String) -> PathBuf {
    path.push(part);
    path
}

/// The marker of a part of an encoded name that more parts follow (`encoded_name`).
const CONTINUED_PART: &str = "c-";

/// The marker of the last part of the name of a directory (`encoded_name`).
const DIRECTORY_PART: &str = "d-";

/// The marker of the last part of the name of a blob (`encoded_name`).
const BLOB_PART: &str = "b-";

/// The largest number of hex characters in one part of an encoded name. With its marker, a part
/// has at most 242 bytes, and the filesystems of the hosts that run Golem accept a file name of
/// 255 bytes.
const PART_HEX_LENGTH: usize = 240;

/// Gives the file names that hold one name of a blob path on disk, from the first to the last.
///
/// The name is written as lowercase hex, so each character of a name keeps its meaning on every
/// host: a `\` or a `:` is not a separator or a prefix of the host, and two names that differ
/// only in the case of their letters stay two names on a filesystem that ignores case. The hex is
/// cut into parts of at most [`PART_HEX_LENGTH`] characters, so a long name stays below the name
/// limit of the filesystem. Each part but the last is a directory with the marker
/// [`CONTINUED_PART`]. The last part has the marker [`DIRECTORY_PART`] when it names the
/// directory of the name, and [`BLOB_PART`] when it names the file of a blob, so the two have
/// different names on disk.
fn encoded_name(name: &str, entry: PathEntry) -> impl Iterator<Item = String> + use<> {
    let hex = hex::encode(name);
    let parts = hex.len().div_ceil(PART_HEX_LENGTH);
    (0..parts).map(move |index| {
        let marker = if index + 1 < parts {
            CONTINUED_PART
        } else if entry == PathEntry::Directory {
            DIRECTORY_PART
        } else {
            BLOB_PART
        };
        let end = ((index + 1) * PART_HEX_LENGTH).min(hex.len());
        format!("{marker}{}", &hex[index * PART_HEX_LENGTH..end])
    })
}

/// Gives the blob path of the file or directory at `physical`, which is below `root`, the
/// directory of its namespace: the names that the file names below `root` encode
/// (`encoded_name`), with `/` between two names.
///
/// A file name that `encoded_name` does not give, and a path that ends in a part that more parts
/// follow, give an error of the kind [`ErrorKind::InvalidData`].
fn blob_path_of(physical: &Path, root: &Path) -> std::io::Result<PathBuf> {
    let invalid = || {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("the file {physical:?} is not a file of the blob storage"),
        )
    };
    let relative = physical.strip_prefix(root).map_err(std::io::Error::other)?;
    let (names, open_hex) = relative.components().try_fold(
        (String::new(), String::new()),
        |(mut names, mut hex), component| {
            let part = component.as_os_str().to_str().ok_or_else(invalid)?;
            if let Some(chunk) = part.strip_prefix(CONTINUED_PART) {
                hex.push_str(chunk);
                Ok((names, hex))
            } else if let Some(chunk) = part
                .strip_prefix(DIRECTORY_PART)
                .or_else(|| part.strip_prefix(BLOB_PART))
            {
                hex.push_str(chunk);
                let name = hex::decode(&hex)
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .ok_or_else(invalid)?;
                if !names.is_empty() {
                    names.push('/');
                }
                names.push_str(&name);
                hex.clear();
                Ok((names, hex))
            } else {
                Err(invalid())
            }
        },
    )?;
    if open_hex.is_empty() {
        Ok(PathBuf::from(names))
    } else {
        Err(invalid())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod missing_copy_tests {
    use super::FileSystemBlobStorage;
    use crate::storage::blob::{BlobMissingError, BlobStorage, BlobStorageNamespace};
    use golem_common::model::environment::EnvironmentId;
    use std::path::Path;
    use test_r::test;
    use uuid::Uuid;

    #[test]
    async fn copy_missing_source_gives_typed_error_and_preserves_target() {
        let root = tempfile::tempdir().unwrap();
        let storage = FileSystemBlobStorage::new(root.path()).await.unwrap();
        let namespace = BlobStorageNamespace::CustomStorage {
            environment_id: EnvironmentId(Uuid::nil()),
        };
        let from = Path::new("missing/./blob");
        let to = Path::new("target");
        storage
            .put_raw("test", "put-raw", namespace.clone(), to, b"unchanged")
            .await
            .unwrap();

        let error = storage
            .copy("test", "copy", namespace.clone(), from, to)
            .await
            .unwrap_err();

        assert_eq!(error.downcast_ref::<BlobMissingError>().unwrap().path, from);
        assert_eq!(
            storage
                .get_raw("test", "get-raw", namespace, to)
                .await
                .unwrap(),
            Some(b"unchanged".to_vec())
        );
    }
}
