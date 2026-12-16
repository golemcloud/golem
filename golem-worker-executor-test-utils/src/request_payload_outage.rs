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

//! A blob storage fault that makes the stored request payloads of selected durable calls
//! unavailable.
//!
//! A `Start` stores its request in blob storage only when the request is larger than
//! `oplog.max_payload_size`; a test sets that limit to 1 so that every request is stored there.

use crate::blob_storage_decorator::{BlobStorageDecorator, BlobStorageInner, WrappedBlobStorage};
use async_trait::async_trait;
use golem_common::model::oplog::HostRequest;
use golem_common::serialization::decode;
use golem_service_base::storage::blob::{BlobStorageNamespace, NormalizedBlobPath};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub struct RequestPayloadOutage {
    selects: fn(&HostRequest) -> bool,
    paths: Mutex<HashSet<PathBuf>>,
    unavailable: AtomicBool,
}

impl RequestPayloadOutage {
    /// Selects the stored requests that `selects` accepts. They stay readable until
    /// [`Self::make_unavailable`].
    pub fn new(selects: fn(&HostRequest) -> bool) -> Self {
        Self {
            selects,
            paths: Mutex::new(HashSet::new()),
            unavailable: AtomicBool::new(false),
        }
    }

    /// The number of selected requests that the executor stored.
    pub fn stored_requests(&self) -> usize {
        self.paths.lock().unwrap().len()
    }

    /// Fails every later read of a selected request.
    pub fn make_unavailable(&self) {
        self.unavailable.store(true, Ordering::SeqCst);
    }

    /// Lets later reads of the selected requests succeed again.
    pub fn make_available(&self) {
        self.unavailable.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl BlobStorageDecorator for RequestPayloadOutage {
    async fn put_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target: &'static str,
        operation: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        if matches!(&namespace, BlobStorageNamespace::OplogPayload { .. })
            && decode::<HostRequest>(data).is_ok_and(|request| (self.selects)(&request))
        {
            self.paths.lock().unwrap().insert(path.to_path_buf());
        }
        inner
            .put_raw_at(target, operation, namespace, path, data)
            .await
    }

    async fn get_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target: &'static str,
        operation: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if self.unavailable.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::OplogPayload { .. })
            && self.paths.lock().unwrap().contains(&path.to_path_buf())
        {
            anyhow::bail!("the stored request payload is unavailable");
        }
        inner.get_raw_at(target, operation, namespace, path).await
    }
}
