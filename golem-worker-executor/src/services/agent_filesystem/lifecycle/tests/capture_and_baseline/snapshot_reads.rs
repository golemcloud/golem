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
use golem_common::model::filesystem::{FileByteSelection, FileReadError, FileReadHead};
use golem_common::model::oplog::OplogIndex;
use golem_service_base::model::FileReadResponse;
use test_r::test;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The restore of the files of a capture directory, with its own slots of the reads.
struct CaptureRestore {
    capture: tempfile::TempDir,
    slots: Arc<Semaphore>,
    /// The paths of the capture directory that the restores of one file wrote, in order.
    restored: std::sync::Mutex<Vec<PathBuf>>,
}

impl CaptureRestore {
    fn new(files: &[(&str, &[u8])], record: &serde_json::Value, slots: usize) -> Self {
        let capture = tempfile::tempdir().unwrap();
        write_capture_directory(capture.path(), files, record);
        Self {
            capture,
            slots: Arc::new(Semaphore::new(slots)),
            restored: std::sync::Mutex::default(),
        }
    }

    /// Takes away the write permission of the saved file at `path` of the tree.
    fn make_read_only(&self, path: &str) {
        let path = self.capture.path().join("tree").join(path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
}

impl RestoreFile for CaptureRestore {
    fn try_read_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.slots).try_acquire_owned().ok()
    }

    async fn restore_file(&self, path: &Path, into: &Path) -> Result<SavedEntry, anyhow::Error> {
        self.restored.lock().unwrap().push(path.to_path_buf());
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

/// Reads `path` from the snapshot that `restore` gives, where the start installs
/// `initial_files`.
async fn read(
    store: &InitialFileStore,
    scratch: &HostDirectory,
    restore: &CaptureRestore,
    initial_files: &[InitialAgentFile],
    path: &str,
) -> Result<FileReadResponse, SnapshotReadFailure> {
    read_snapshot_file(
        scratch.path(),
        &store.loader,
        store.environment_id,
        StartSnapshot {
            restore,
            index: OplogIndex::from_u64(7),
            initial_files,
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

    let held = read(&store, &scratch, &restore, &[], "/a.txt")
        .await
        .unwrap();
    assert_eq!(
        read(&store, &scratch, &restore, &[], "/a.txt")
            .await
            .map(drop),
        Err(SnapshotReadFailure::Read(FileReadError::Busy))
    );
    drop(held);
    let read_again = read(&store, &scratch, &restore, &[], "/a.txt")
        .await
        .unwrap();
    assert_eq!(content(read_again).await, Ok(b"saved".to_vec()));
}

#[test]
async fn a_read_applies_the_initial_file_rule_of_a_start_to_its_path() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let read_only = AgentFilePermissions::ReadOnly;
    let read_write = AgentFilePermissions::ReadWrite;
    let old_replaced = store.declare("/replaced.txt", read_only, b"old").await;
    let new_replaced = store.declare("/replaced.txt", read_only, b"new").await;
    let old_left_out = store.declare("/left-out.txt", read_only, b"old").await;
    let new_left_out = store.declare("/left-out.txt", read_only, b"new").await;
    let old_changed = store.declare("/changed.txt", read_write, b"old").await;
    let new_changed = store.declare("/changed.txt", read_write, b"new").await;
    let old_writable = store.declare("/writable.txt", read_only, b"old").await;
    let new_writable = store.declare("/writable.txt", read_only, b"new").await;
    let dropped = store.declare("/dropped.txt", read_only, b"old").await;
    let added = store.declare("/added.txt", read_only, b"new").await;
    let occupied = store.declare("/occupied.txt", read_only, b"new").await;
    let kept = store.declare("/kept.txt", read_write, b"old").await;
    let restore = CaptureRestore::new(
        &[
            ("replaced.txt", b"old"),
            ("changed.txt", b"bad"),
            ("writable.txt", b"old"),
            ("dropped.txt", b"old"),
            ("occupied.txt", b"agent"),
            ("kept.txt", b"agent"),
        ],
        &record(
            &[
                &old_replaced,
                &old_left_out,
                &old_changed,
                &old_writable,
                &dropped,
                &kept,
            ],
            serde_json::json!(["left-out.txt"]),
            serde_json::json!([]),
        ),
        1,
    );
    restore.make_read_only("replaced.txt");
    restore.make_read_only("dropped.txt");
    let initial_files = [
        new_replaced,
        new_left_out,
        new_changed,
        new_writable,
        added,
        occupied,
        kept,
    ];

    let mut found = Vec::new();
    for path in [
        "/replaced.txt",
        "/left-out.txt",
        "/changed.txt",
        "/writable.txt",
        "/dropped.txt",
        "/added.txt",
        "/occupied.txt",
        "/kept.txt",
    ] {
        let response = read(&store, &scratch, &restore, &initial_files, path)
            .await
            .unwrap();
        found.push((path, content(response).await));
    }
    assert_eq!(
        found,
        vec![
            // The start replaces the old initial file.
            ("/replaced.txt", Ok(b"new".to_vec())),
            ("/left-out.txt", Ok(b"new".to_vec())),
            // The agent changed the file to other content of the same size, so the install has a
            // conflict.
            ("/changed.txt", Ok(b"bad".to_vec())),
            // A read-only declaration does not match a file with write permission.
            ("/writable.txt", Ok(b"old".to_vec())),
            // The start removes the old initial file that the new revision does not declare.
            ("/dropped.txt", Err(FileReadHead::Absent)),
            // The start seeds a new initial file at an empty path.
            ("/added.txt", Ok(b"new".to_vec())),
            // The agent put a file at the path of a new declaration, so the install has a
            // conflict.
            ("/occupied.txt", Ok(b"agent".to_vec())),
            // An unchanged declaration keeps what the agent saved.
            ("/kept.txt", Ok(b"agent".to_vec())),
        ]
    );
}

#[test]
async fn a_record_that_a_start_cannot_use_is_a_failed_restore() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let valid = record(&[], serde_json::json!([]), serde_json::json!([]));
    let undecodable = CaptureRestore::new(&[("a.txt", b"saved")], &valid, 1);
    std::fs::write(
        undecodable.capture.path().join("record.json"),
        b"not a record",
    )
    .unwrap();
    let missing = CaptureRestore::new(&[("a.txt", b"saved")], &valid, 1);
    std::fs::remove_file(missing.capture.path().join("record.json")).unwrap();
    let undeclared_left_out = CaptureRestore::new(
        &[("a.txt", b"saved")],
        &record(&[], serde_json::json!(["b.txt"]), serde_json::json!([])),
        1,
    );

    for restore in [&undecodable, &missing, &undeclared_left_out] {
        assert_eq!(
            read(&store, &scratch, restore, &[], "/a.txt")
                .await
                .map(drop),
            Err(SnapshotReadFailure::Restore)
        );
    }
}

#[test]
async fn a_read_applies_the_install_of_a_start_above_and_below_its_path() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let read_only = AgentFilePermissions::ReadOnly;
    let replaced_by_directory = store.declare("/a", read_only, b"old").await;
    let under_replaced = store.declare("/a/b", read_only, b"new").await;
    let in_new_directory = store.declare("/x/y", read_only, b"new").await;
    let changed_by_agent = store.declare("/c", read_only, b"old").await;
    let under_changed = store.declare("/c/d", read_only, b"new").await;
    let restore = CaptureRestore::new(
        &[("c", b"bad")],
        &record(
            &[&replaced_by_directory, &changed_by_agent],
            serde_json::json!(["a"]),
            serde_json::json!([]),
        ),
        1,
    );
    let initial_files = [under_replaced, in_new_directory, under_changed];

    let mut found = Vec::new();
    for path in ["/a/b", "/a", "/x", "/x/y", "/c/d", "/c"] {
        let response = read(&store, &scratch, &restore, &initial_files, path)
            .await
            .unwrap();
        found.push((path, content(response).await));
    }
    assert_eq!(
        found,
        vec![
            // The start removes the old initial file /a and seeds /a/b.
            ("/a/b", Ok(b"new".to_vec())),
            ("/a", Err(FileReadHead::NotRegular)),
            // A seed of /x/y makes the directory /x.
            ("/x", Err(FileReadHead::NotRegular)),
            ("/x/y", Ok(b"new".to_vec())),
            // The agent changed /c, so the start finds a conflict there and the read gives what
            // the snapshot holds.
            ("/c/d", Err(FileReadHead::NotRegular)),
            ("/c", Ok(b"bad".to_vec())),
        ]
    );
}

#[test]
async fn a_read_gives_the_saved_directory_where_a_declared_file_replaces_it() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let read_only = AgentFilePermissions::ReadOnly;
    let dropped = store.declare("/d/old", read_only, b"old").await;
    let replacing = store.declare("/d", read_only, b"new").await;
    let restore = CaptureRestore::new(
        &[("d/old", b"old")],
        &record(&[&dropped], serde_json::json!([]), serde_json::json!([])),
        1,
    );
    restore.make_read_only("d/old");
    let initial_files = [replacing];

    let mut found = Vec::new();
    for path in ["/d", "/d/old"] {
        let response = read(&store, &scratch, &restore, &initial_files, path)
            .await
            .unwrap();
        found.push((path, content(response).await));
    }
    // A start that finds only dropped initial files in /d removes them and seeds /d. A read
    // cannot list the saved directory, so it gives what the snapshot holds until the agent
    // starts again.
    assert_eq!(
        found,
        vec![
            ("/d", Err(FileReadHead::NotRegular)),
            ("/d/old", Ok(b"old".to_vec())),
        ]
    );
}

#[test]
async fn a_read_looks_only_at_the_declarations_that_change() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let read_write = AgentFilePermissions::ReadWrite;
    let first = store.declare("/assets/a", read_write, b"a").await;
    let second = store.declare("/assets/b", read_write, b"b").await;
    let added = store.declare("/assets/new", read_write, b"new").await;
    let restore = CaptureRestore::new(
        &[("assets/a", b"a"), ("assets/b", b"b")],
        &record(
            &[&first, &second],
            serde_json::json!([]),
            serde_json::json!([]),
        ),
        1,
    );
    let initial_files = [first, second, added];

    let response = read(&store, &scratch, &restore, &initial_files, "/assets")
        .await
        .unwrap();

    assert_eq!(content(response).await, Err(FileReadHead::NotRegular));
    // The unchanged declarations below the path need no restore.
    assert_eq!(
        restore.restored.lock().unwrap().clone(),
        ["record.json", "tree/assets", "tree/assets/new"]
            .map(PathBuf::from)
            .to_vec()
    );
}
