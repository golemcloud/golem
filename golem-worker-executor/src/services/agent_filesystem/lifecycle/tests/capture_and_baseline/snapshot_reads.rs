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

use super::*;
use crate::filesystem_snapshot::SavedEntry;
use golem_common::model::filesystem::{
    FileByteSelection, FileReadError, FileReadHead, FileReadSource,
};
use golem_common::model::oplog::OplogIndex;
use golem_service_base::model::FileReadResponse;
use test_r::test;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The restore of the files of a capture directory, with its own slots of the reads.
struct CaptureRestore {
    capture: tempfile::TempDir,
    slots: Arc<Semaphore>,
}

impl CaptureRestore {
    fn new(files: &[(&str, &[u8])], record: &serde_json::Value, slots: usize) -> Self {
        let capture = tempfile::tempdir().unwrap();
        write_capture_directory(capture.path(), files, record);
        Self {
            capture,
            slots: Arc::new(Semaphore::new(slots)),
        }
    }
}

impl RestoreFile for CaptureRestore {
    fn try_read_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.slots).try_acquire_owned().ok()
    }

    async fn restore_file(&self, path: &Path, into: &Path) -> Result<SavedEntry, anyhow::Error> {
        let source = self.capture.path().join(path);
        Ok(match std::fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.is_file() => {
                std::fs::copy(&source, into.join(path.file_name().unwrap()))?;
                SavedEntry::File
            }
            Ok(metadata) if metadata.is_symlink() => SavedEntry::Symlink,
            Ok(_) => SavedEntry::NotRegular,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => SavedEntry::Absent,
            Err(_) => SavedEntry::NotRegular,
        })
    }
}

/// Reads `path` from the snapshot that `restore` gives.
async fn read(
    store: &InitialFileStore,
    scratch: &HostDirectory,
    restore: &CaptureRestore,
    path: &str,
) -> Result<FileReadResponse, SnapshotReadFailure> {
    read_snapshot_file(
        scratch.path(),
        &store.loader,
        store.environment_id,
        restore,
        FileReadSource::Snapshot {
            index: OplogIndex::from_u64(7),
        },
        path,
        FileByteSelection::Full,
    )
    .await
}

/// The content of the file of `response`, or the head when the path names no regular file.
async fn content(response: FileReadResponse) -> Result<Vec<u8>, FileReadHead> {
    match response.head {
        FileReadHead::File(_) => Ok(response
            .body
            .map(|chunk| chunk.unwrap().to_vec())
            .concat()
            .await),
        head => Err(head),
    }
}

#[test]
async fn a_read_without_a_free_slot_is_busy_until_the_held_body_drops() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let restore = CaptureRestore::new(
        &[("a.txt", b"saved")],
        &record(&[], serde_json::json!([]), serde_json::json!([])),
        1,
    );

    let held = read(&store, &scratch, &restore, "/a.txt").await.unwrap();
    assert_eq!(
        read(&store, &scratch, &restore, "/a.txt").await.map(drop),
        Err(SnapshotReadFailure::Read(FileReadError::Busy))
    );
    drop(held);
    let read_again = read(&store, &scratch, &restore, "/a.txt").await.unwrap();
    assert_eq!(content(read_again).await, Ok(b"saved".to_vec()));
}
