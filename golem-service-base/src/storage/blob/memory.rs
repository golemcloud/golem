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

use crate::config::S3BlobStorageConfig;
use crate::storage::blob::s3::{
    S3BlobStorageFactory, S3StartupNamespace, startup_failure, startup_scopes,
};
use crate::storage::blob::{
    BLOB_STREAM_CHUNK_SIZE, BlobMetadata, BlobRangeStream, BlobStorage, BlobStorageBackend,
    BlobStorageNamespace, ExistsResult, ListedBlob, NormalizedBlobPath, PutIfAbsent,
    blob_child_path, validate_range,
};
use anyhow::Error;
use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use futures::stream::BoxStream;
use golem_common::model::Timestamp;
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    pin::Pin,
    sync::Arc,
};
use tokio::sync::RwLock;

/// Returns prepared storage or a prepared failure after configuration validation.
#[derive(Debug)]
pub struct InMemoryS3BlobStorageFactory {
    result: Result<Arc<InMemoryBlobStorage>, Error>,
}

impl InMemoryS3BlobStorageFactory {
    pub fn ready(storage: Arc<InMemoryBlobStorage>) -> Self {
        Self {
            result: Ok(storage),
        }
    }

    /// Returns the prepared failure for any valid configuration.
    pub fn failed(error: impl Into<Error>) -> Self {
        Self {
            result: Err(error.into()),
        }
    }
}

#[async_trait]
impl S3BlobStorageFactory for InMemoryS3BlobStorageFactory {
    async fn create(
        self,
        config: S3BlobStorageConfig,
        startup_namespaces: &[S3StartupNamespace],
    ) -> Result<Arc<dyn BlobStorage>, Error> {
        config.validate()?;
        let scopes = startup_scopes(&config, startup_namespaces)?;
        self.result
            .map(|storage| storage as Arc<dyn BlobStorage>)
            .map_err(|error| startup_failure(scopes[0].0, error))
    }
}

/// The place of one blob, or of one directory that `create_dir` made.
///
/// A blob has the path of the directory that holds it and its own name. A directory has its own
/// path and no name. A directory that only holds blobs has no key, because the keys of the blobs
/// below it tell that it is there. S3 keeps the same record, where a key is an object key and a
/// directory of `create_dir` is a marker object, so the two backends give the same answers.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct Key {
    namespace: BlobStorageNamespace,
    dir: String,
    file: Option<String>,
}

#[derive(Debug, Clone)]
enum Entry {
    /// A directory that `create_dir` made, with the time of the last such call.
    Directory {
        created_at: Timestamp,
    },
    File {
        data: Bytes,
        metadata: BlobMetadata,
    },
}

#[derive(Debug)]
pub struct InMemoryBlobStorage {
    data: RwLock<BTreeMap<Key, Entry>>,
}

impl Default for InMemoryBlobStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryBlobStorage {
    pub fn new() -> Self {
        Self {
            data: RwLock::new(BTreeMap::new()),
        }
    }

    fn file_entry(data: Bytes) -> Entry {
        Entry::File {
            metadata: BlobMetadata {
                size: data.len() as u64,
                last_modified_at: Timestamp::now_utc(),
            },
            data,
        }
    }

    /// Gives the key of the blob at the path.
    ///
    /// The path is not at the root of the namespace.
    fn blob_key(namespace: BlobStorageNamespace, path: &NormalizedBlobPath) -> Result<Key, Error> {
        Ok(Key {
            namespace,
            dir: path.parent_text()?,
            file: Some(path.file_name_text()?),
        })
    }

    /// Gives every key in the directory, or below it at any depth.
    ///
    /// An empty `dir` is the root of the namespace and gives every key of the namespace. A blob at
    /// the path of the directory is not in it, because the directory of that blob is the one above.
    fn entries_in_dir<'a>(
        data: &'a BTreeMap<Key, Entry>,
        namespace: &BlobStorageNamespace,
        dir: &str,
    ) -> Box<dyn Iterator<Item = (&'a Key, &'a Entry)> + 'a> {
        let namespace_start = Key {
            namespace: namespace.clone(),
            dir: String::new(),
            file: None,
        };

        if dir.is_empty() {
            let namespace = namespace.clone();
            return Box::new(
                data.range(namespace_start..)
                    .take_while(move |(key, _)| key.namespace == namespace),
            );
        }

        let exact_start = Key {
            namespace: namespace.clone(),
            dir: dir.to_owned(),
            file: None,
        };
        let exact_namespace = namespace.clone();
        let exact_dir = dir.to_owned();
        let exact = data
            .range(exact_start..)
            .take_while(move |(key, _)| key.namespace == exact_namespace && key.dir == exact_dir);

        let nested = format!("{dir}/");
        let nested_start = Key {
            namespace: namespace.clone(),
            dir: nested.clone(),
            file: None,
        };
        let nested_namespace = namespace.clone();
        let descendants = data.range(nested_start..).take_while(move |(key, _)| {
            key.namespace == nested_namespace && key.dir.starts_with(&nested)
        });

        Box::new(exact.chain(descendants))
    }

    /// Gives the paths that `list_dir` gives for the directory at the path.
    ///
    /// These are the blobs directly in the directory, and each directory that `create_dir` made
    /// below it, at any depth. A blob and a directory can hold one path, and then the storage has
    /// a key for the blob and a key for the directory. The result gives the path one time. The
    /// path can be a root path.
    fn listing(
        data: &BTreeMap<Key, Entry>,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<Vec<PathBuf>, Error> {
        let dir = path.text()?;
        Ok(Self::entries_in_dir(data, namespace, &dir)
            .filter_map(|(key, _)| match &key.file {
                Some(file) if key.dir == dir => Some(blob_child_path(&dir, file).into()),
                None if key.dir != dir => Some(PathBuf::from(&key.dir)),
                _ => None,
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect())
    }

    /// Gives each blob in the directory at the path or below it, at any depth, with its size. A
    /// directory that `create_dir` made is not a blob. The path can be a root path.
    fn blobs_below(
        data: &BTreeMap<Key, Entry>,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<Box<[ListedBlob]>, Error> {
        Ok(Self::entries_in_dir(data, namespace, &path.text()?)
            .filter_map(|(key, entry)| match (&key.file, entry) {
                (Some(name), Entry::File { metadata, .. }) => Some(ListedBlob {
                    path: blob_child_path(&key.dir, name),
                    size: metadata.size,
                }),
                _ => None,
            })
            .collect())
    }

    /// Tells what the path has. The path is not at the root of the namespace.
    ///
    /// A blob at the path wins over a directory at the same path, because the other backends
    /// answer that way: a key that holds bytes is a file, whatever sits below it. A directory
    /// that only holds blobs has no key of its own, so the keys below it tell that it is there.
    /// This is the range that `delete_dir` removes.
    fn existence(
        data: &BTreeMap<Key, Entry>,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<ExistsResult, Error> {
        Ok(
            if data.contains_key(&Self::blob_key(namespace.clone(), path)?) {
                ExistsResult::File
            } else if Self::entries_in_dir(data, namespace, &path.text()?)
                .next()
                .is_some()
            {
                ExistsResult::Directory
            } else {
                ExistsResult::DoesNotExist
            },
        )
    }

    /// Gives the metadata of the blob at the path, or else of the directory that `create_dir`
    /// made at the path. The path is not at the root of the namespace.
    ///
    /// A directory that `create_dir` made has a size of zero and the time of that call. A
    /// directory that only holds blobs has no key, so it has no metadata of its own.
    fn metadata(
        data: &BTreeMap<Key, Entry>,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<Option<BlobMetadata>, Error> {
        let dir_key = Key {
            namespace: namespace.clone(),
            dir: path.text()?,
            file: None,
        };
        Ok(match data.get(&Self::blob_key(namespace.clone(), path)?) {
            Some(Entry::File { metadata, .. }) => Some(metadata.clone()),
            _ => match data.get(&dir_key) {
                Some(Entry::Directory { created_at }) => Some(BlobMetadata {
                    size: 0,
                    last_modified_at: *created_at,
                }),
                _ => None,
            },
        })
    }
}

#[async_trait]
impl BlobStorageBackend for InMemoryBlobStorage {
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
        let key = Self::blob_key(namespace.clone(), path)?;
        let reservation = hex::decode(validator)?;
        let mut data = self.data.write().await;
        let Some(entry @ Entry::File { .. }) = data.get_mut(&key) else {
            return Ok(false);
        };
        if matches!(entry, Entry::File { data, .. } if data.as_ref() == reservation.as_slice()) {
            *entry = Self::file_entry(Bytes::copy_from_slice(chunk));
            Ok(true)
        } else {
            Ok(false)
        }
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

    async fn put_published_file_if_absent_at(
        &self,
        path: &NormalizedBlobPath<'_>,
        file: tempfile::NamedTempFile,
    ) -> Result<PutIfAbsent, Error> {
        let key = Self::blob_key(BlobStorageNamespace::PublishedBlobs, path)?;
        // This backend is itself the in-memory store. Keep only the stored copy.
        let mut storage = self.data.write().await;
        match storage.entry(key) {
            std::collections::btree_map::Entry::Occupied(_) => Ok(PutIfAbsent::AlreadyExists),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Self::file_entry(tokio::fs::read(file.path()).await?.into()));
                Ok(PutIfAbsent::Written)
            }
        }
    }

    async fn get_raw_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        let key = Self::blob_key(namespace, path)?;
        let data = self.data.read().await;
        Ok(data.get(&key).and_then(|entry| match entry {
            Entry::File { data, .. } => Some(data.to_vec()),
            Entry::Directory { .. } => None,
        }))
    }

    async fn get_stream_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BoxStream<'static, Result<Bytes, Error>>>, Error> {
        let key = Self::blob_key(namespace, path)?;
        let data = self.data.read().await;
        Ok(data.get(&key).and_then(|entry| match entry {
            Entry::File { data, .. } if key.namespace == BlobStorageNamespace::PublishedBlobs => {
                let data = data.clone();
                Some(
                    Box::pin(futures::stream::unfold(data, |mut data| async move {
                        if data.is_empty() {
                            None
                        } else {
                            let block = data.split_to(data.len().min(BLOB_STREAM_CHUNK_SIZE));
                            Some((Ok(block), data))
                        }
                    })) as BoxStream<'static, _>,
                )
            }
            Entry::File { data, .. } => {
                let stream = tokio_stream::once(Ok(data.clone()));
                let boxed: Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>> =
                    Box::pin(stream);
                Some(boxed)
            }
            Entry::Directory { .. } => None,
        }))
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
        let key = Self::blob_key(namespace, path)?;
        let data = self
            .data
            .read()
            .await
            .get(&key)
            .and_then(|entry| match entry {
                Entry::File { data, .. } => Some(data.clone()),
                Entry::Directory { .. } => None,
            });
        let Some(data) = data else { return Ok(None) };
        let total_size = data.len() as u64;
        validate_range(offset, length, total_size)?;
        let selected = data.slice(offset as usize..(offset + length) as usize);
        let stream = futures::stream::unfold(selected, |mut data| async {
            if data.is_empty() {
                return None;
            }
            let chunk = data.split_to(data.len().min(BLOB_STREAM_CHUNK_SIZE));
            Some((Ok(chunk), data))
        });
        Ok(Some(BlobRangeStream {
            total_size,
            stream: Box::pin(stream),
        }))
    }

    async fn get_metadata_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BlobMetadata>, Error> {
        Self::metadata(&*self.data.read().await, &namespace, path)
    }

    async fn put_raw_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<(), Error> {
        let key = Self::blob_key(namespace, path)?;
        let entry = Self::file_entry(Bytes::copy_from_slice(data));
        self.data.write().await.insert(key, entry);

        Ok(())
    }

    async fn copy_between_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        from_namespace: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_namespace: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> Result<bool, Error> {
        let (from_key, to_key) = (
            Self::blob_key(from_namespace, from)?,
            Self::blob_key(to_namespace, to)?,
        );
        let mut data = self.data.write().await;
        let copied = match data.get(&from_key) {
            Some(Entry::File { data: content, .. }) => Self::file_entry(content.clone()),
            Some(Entry::Directory { .. }) | None => return Ok(false),
        };
        data.insert(to_key, copied);
        Ok(true)
    }

    async fn put_raw_if_absent_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<PutIfAbsent, Error> {
        // A directory that `create_dir` made has a key without a file name, so only a blob at
        // the path holds this key. The insert refuses a key that is there, in one step.
        let key = Self::blob_key(namespace, path)?;
        let mut entries = self.data.write().await;
        match entries.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Self::file_entry(Bytes::copy_from_slice(data)));
                Ok(PutIfAbsent::Written)
            }
            std::collections::btree_map::Entry::Occupied(_) => Ok(PutIfAbsent::AlreadyExists),
        }
    }

    async fn delete_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        let key = Self::blob_key(namespace, path)?;
        self.data.write().await.remove(&key);

        Ok(())
    }

    async fn create_dir_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        let key = Key {
            namespace,
            dir: path.text()?,
            file: None,
        };

        self.data.write().await.insert(
            key,
            Entry::Directory {
                created_at: Timestamp::now_utc(),
            },
        );

        Ok(())
    }

    async fn list_dir_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Vec<PathBuf>, Error> {
        Self::listing(&*self.data.read().await, &namespace, path)
    }

    async fn list_blobs_below_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Box<[ListedBlob]>, Error> {
        Self::blobs_below(&*self.data.read().await, &namespace, path)
    }

    async fn delete_dir_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<u64>, Error> {
        let dir = path.text()?;

        // A directory that only holds blobs has no key of its own, so the keys below it tell
        // that it is there. They go with it, at any depth.
        let mut data = self.data.write().await;
        let keys = Self::entries_in_dir(&data, &namespace, &dir)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        if keys.is_empty() {
            return Ok(None);
        }
        let bytes = keys
            .iter()
            .filter_map(|key| data.remove(key))
            .map(|entry| match entry {
                Entry::File { metadata, .. } => metadata.size,
                Entry::Directory { .. } => 0,
            })
            .sum();

        Ok(Some(bytes))
    }

    async fn exists_at(
        &self,
        _target_label: &'static str,
        _op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<ExistsResult, Error> {
        Self::existence(&*self.data.read().await, &namespace, path)
    }
}

#[cfg(test)]
mod tests;
