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
use crate::filesystem_snapshot::{SavedEntry, SavedListing, SavedNode, SavedNodeKind};
use golem_common::model::filesystem::{
    FileByteSelection, FileReadError, FileReadHead, FileReadSource,
};
use golem_common::model::oplog::OplogIndex;
use golem_service_base::model::{
    ComponentFileSystemNode, ComponentFileSystemNodeDetails, FileReadResponse,
    GetFileSystemNodeResult,
};
use std::time::Duration;
use test_r::test;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

/// The restore of the files of a capture directory, with its own slots of the reads.
struct CaptureRestore {
    capture: tempfile::TempDir,
    slots: Arc<Semaphore>,
    idle_timeout: Duration,
    /// The paths of the capture directory that the restores of one file wrote, in order.
    restored: std::sync::Mutex<Vec<PathBuf>>,
    /// The hold of the next restore of one file.
    held: std::sync::Mutex<Option<RestoreHold>>,
    /// The paths of the capture directory that the listings listed, in order.
    listed: std::sync::Mutex<Vec<PathBuf>>,
    /// The hold of the next listing: it says that it started, and it lists when the test
    /// releases it.
    held_listing: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

/// What a held restore of one file waits on: it says that it started, it writes the file when the
/// test releases it, and it tells how the write ended.
struct RestoreHold {
    started: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    written: oneshot::Sender<Result<SavedEntry, String>>,
}

/// The test side of a held restore of one file.
struct HeldRestore {
    started: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
    written: oneshot::Receiver<Result<SavedEntry, String>>,
}

impl CaptureRestore {
    fn new(files: &[(&str, &[u8])], record: &serde_json::Value, slots: usize) -> Arc<Self> {
        Self::with_idle_timeout(files, record, slots, Duration::from_secs(60))
    }

    fn with_idle_timeout(
        files: &[(&str, &[u8])],
        record: &serde_json::Value,
        slots: usize,
        idle_timeout: Duration,
    ) -> Arc<Self> {
        let capture = tempfile::tempdir().unwrap();
        write_capture_directory(capture.path(), files, record);
        Arc::new(Self {
            capture,
            slots: Arc::new(Semaphore::new(slots)),
            idle_timeout,
            restored: std::sync::Mutex::default(),
            held: std::sync::Mutex::default(),
            listed: std::sync::Mutex::default(),
            held_listing: std::sync::Mutex::default(),
        })
    }

    /// Holds the next listing, which runs on when its caller drops, as a store call does. Gives the
    /// receiver of its start and the sender of its release.
    fn hold_next_listing(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, started_receiver) = oneshot::channel();
        let (release_sender, release) = oneshot::channel();
        *self.held_listing.lock().unwrap() = Some((started, release));
        (started_receiver, release_sender)
    }

    /// Holds the next restore of one file. The held restore runs as a job of its own, as a
    /// blocking task of the store does, so it runs on when its caller drops.
    fn hold_next_restore(&self) -> HeldRestore {
        let (started, started_receiver) = oneshot::channel();
        let (release_sender, release) = oneshot::channel();
        let (written, written_receiver) = oneshot::channel();
        *self.held.lock().unwrap() = Some(RestoreHold {
            started,
            release,
            written,
        });
        HeldRestore {
            started: started_receiver,
            release: release_sender,
            written: written_receiver,
        }
    }
}

impl RestoreFile for CaptureRestore {
    fn try_read_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.slots).try_acquire_owned().ok()
    }

    fn read_idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    async fn restore_file(&self, path: &Path, into: &Path) -> Result<SavedEntry, anyhow::Error> {
        self.restored.lock().unwrap().push(path.to_path_buf());
        let source = self.capture.path().join(path);
        let into = into.join(path.file_name().unwrap());
        let restore = move || {
            anyhow::Ok(match std::fs::symlink_metadata(&source) {
                Ok(metadata) if metadata.is_file() => {
                    std::fs::copy(&source, &into)?;
                    SavedEntry::File
                }
                Ok(metadata) if metadata.is_symlink() => SavedEntry::Symlink,
                Ok(_) => SavedEntry::NotRegular,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => SavedEntry::Absent,
                Err(_) => SavedEntry::NotRegular,
            })
        };
        let held = self.held.lock().unwrap().take();
        match held {
            None => restore(),
            Some(RestoreHold {
                started,
                release,
                written,
            }) => {
                tokio::spawn(async move {
                    let _ = started.send(());
                    let _ = release.await;
                    let result = restore();
                    let _ = written.send(
                        result
                            .as_ref()
                            .map(|entry| *entry)
                            .map_err(|error| format!("{error:#}")),
                    );
                    result
                })
                .await?
            }
        }
    }

    async fn list_directory(&self, path: &Path) -> Result<SavedListing, anyhow::Error> {
        self.listed.lock().unwrap().push(path.to_path_buf());
        let held = self.held_listing.lock().unwrap().take();
        if let Some((started, release)) = held {
            tokio::spawn(async move {
                let _ = started.send(());
                let _ = release.await;
            })
            .await?;
        }
        Ok(self.list_blocking(path)?)
    }
}

impl CaptureRestore {
    /// Lists the path of the capture directory as the store does: the walk follows no symlink.
    fn list_blocking(&self, path: &Path) -> std::io::Result<SavedListing> {
        let node = |path: &Path, metadata: &std::fs::Metadata| SavedNode {
            name: path.file_name().unwrap().into(),
            kind: if metadata.is_file() {
                SavedNodeKind::File {
                    size: metadata.len(),
                }
            } else if metadata.is_dir() {
                SavedNodeKind::Directory
            } else if metadata.is_symlink() {
                SavedNodeKind::Symlink
            } else {
                SavedNodeKind::Other
            },
            modified: metadata.modified().ok(),
            read_only: metadata.permissions().readonly(),
        };
        let components = path.components().collect::<Vec<_>>();
        let mut walked = self.capture.path().to_path_buf();
        for (index, component) in components.iter().enumerate() {
            walked.push(component);
            let metadata = match std::fs::symlink_metadata(&walked) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(SavedListing::Absent);
                }
                Err(error) => return Err(error),
            };
            let last = index + 1 == components.len();
            if metadata.is_symlink() {
                return Ok(SavedListing::Symlink);
            }
            if metadata.is_file() && last {
                return Ok(SavedListing::File(node(&walked, &metadata)));
            }
            if !metadata.is_dir() {
                return Ok(SavedListing::NotRegular);
            }
        }
        let mut nodes = std::fs::read_dir(&walked)?
            .map(|entry| {
                let path = entry?.path();
                let metadata = std::fs::symlink_metadata(&path)?;
                Ok(node(&path, &metadata))
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        nodes.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(SavedListing::Directory(nodes.into_boxed_slice()))
    }
}

/// The names in the directory `scratch`.
fn entries(scratch: &HostDirectory) -> Vec<std::ffi::OsString> {
    std::fs::read_dir(scratch.path().as_path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect()
}

/// The number of open files of this process below `directory`, also of files that were removed.
#[cfg(target_os = "linux")]
fn open_files_below(directory: &Path) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.starts_with(directory))
        .count()
}

/// Reads `path` from the snapshot that `restore` gives.
async fn read(
    store: &InitialFileStore,
    scratch: &HostDirectory,
    restore: &Arc<CaptureRestore>,
    path: &str,
) -> Result<FileReadResponse, SnapshotReadFailure> {
    read_snapshot_file(
        (),
        scratch.path(),
        Arc::clone(&store.loader),
        store.environment_id,
        Arc::clone(restore),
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
    // A dropped body gives its slot back after the removal of its directory.
    let mut read_again = read(&store, &scratch, &restore, "/a.txt").await;
    for _ in 0..500 {
        if !matches!(
            read_again,
            Err(SnapshotReadFailure::Read(FileReadError::Busy))
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        read_again = read(&store, &scratch, &restore, "/a.txt").await;
    }
    assert_eq!(content(read_again.unwrap()).await, Ok(b"saved".to_vec()));
}

#[test]
async fn a_read_gives_the_saved_capture() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let left_out = store
        .declare("/left-out.txt", AgentFilePermissions::ReadOnly, b"declared")
        .await;
    let restore = CaptureRestore::new(
        &[("a.txt", b"saved"), ("dir/b.txt", b"other")],
        &record(
            &[&left_out],
            serde_json::json!(["left-out.txt"]),
            serde_json::json!([{ "first": "a.txt", "others": ["linked/a.txt"] }]),
        ),
        1,
    );

    let mut found = Vec::new();
    for path in [
        "/a.txt",
        "/linked/a.txt",
        "/left-out.txt",
        "/dir/b.txt",
        "/dir",
        "/missing.txt",
        "/left-out.txt/x",
        "/linked/a.txt/x",
    ] {
        let response = read(&store, &scratch, &restore, path).await.unwrap();
        let saved_time = match &response.head {
            FileReadHead::File(metadata) => Some(metadata.modified_at.is_some()),
            _ => None,
        };
        found.push((path, saved_time, content(response).await));
    }
    assert_eq!(
        found,
        vec![
            ("/a.txt", Some(true), Ok(b"saved".to_vec())),
            // The other name of a file with more than one name gives the content of its first
            // name.
            ("/linked/a.txt", Some(true), Ok(b"saved".to_vec())),
            // A left-out file comes from the initial-file cache, without a saved time.
            ("/left-out.txt", Some(false), Ok(b"declared".to_vec())),
            ("/dir/b.txt", Some(true), Ok(b"other".to_vec())),
            ("/dir", None, Err(FileReadHead::NotRegular)),
            ("/missing.txt", None, Err(FileReadHead::Absent)),
            // A file that the record names is no directory.
            ("/left-out.txt/x", None, Err(FileReadHead::NotRegular)),
            ("/linked/a.txt/x", None, Err(FileReadHead::NotRegular)),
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
            read(&store, &scratch, restore, "/a.txt").await.map(drop),
            Err(SnapshotReadFailure::Restore)
        );
    }
}

#[test]
async fn a_read_dropped_before_its_head_keeps_its_slot_and_directory_until_its_restore_ends() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let restore = CaptureRestore::new(
        &[("a.txt", b"saved")],
        &record(&[], serde_json::json!([]), serde_json::json!([])),
        1,
    );
    let held = restore.hold_next_restore();

    {
        let dropped = read(&store, &scratch, &restore, "/a.txt");
        tokio::pin!(dropped);
        tokio::select! {
            result = &mut dropped => panic!("the held read ended: {:?}", result.map(drop)),
            started = held.started => started.unwrap(),
        }
    }
    let while_held = read(&store, &scratch, &restore, "/a.txt").await.map(drop);
    // A directory that went with the caller would go away in this time.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let directories_while_held = entries(&scratch).len();
    held.release.send(()).unwrap();
    let written = held.written.await.unwrap();
    let mut after_release = read(&store, &scratch, &restore, "/a.txt").await;
    for _ in 0..500 {
        if !matches!(
            after_release,
            Err(SnapshotReadFailure::Read(FileReadError::Busy))
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        after_release = read(&store, &scratch, &restore, "/a.txt").await;
    }
    let after_release = content(after_release.unwrap()).await;
    let mut left = Vec::new();
    for _ in 0..500 {
        left = entries(&scratch);
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The restore of the dropped read still writes into its directory, so the read keeps its slot
    // and its directory until the restore ends, and then removes the directory.
    assert_eq!(
        while_held,
        Err(SnapshotReadFailure::Read(FileReadError::Busy))
    );
    assert_eq!(directories_while_held, 1);
    assert_eq!(written, Ok(SavedEntry::File));
    assert_eq!(after_release, Ok(b"saved".to_vec()));
    assert_eq!(left, Vec::<std::ffi::OsString>::new());
}

/// A runtime with one blocking thread, so a test task on it holds back the removal of the
/// directory of a read.
fn one_blocking_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// Holds the one blocking thread until the test sends to the returned sender.
async fn hold_the_blocking_thread() -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
    let (started, started_receiver) = oneshot::channel();
    let (release, release_receiver) = std::sync::mpsc::channel::<()>();
    let blocker = tokio::task::spawn_blocking(move || {
        started.send(()).unwrap();
        release_receiver.recv().unwrap();
    });
    started_receiver.await.unwrap();
    (release, blocker)
}

#[test]
fn a_read_whose_body_ends_gives_its_slot_back_before_the_end() {
    one_blocking_thread().block_on(async {
        let store = InitialFileStore::new().await;
        let scratch = scratch_directory().await;
        let restore = CaptureRestore::new(
            &[("a.txt", b"saved")],
            &record(&[], serde_json::json!([]), serde_json::json!([])),
            1,
        );
        let mut body = read(&store, &scratch, &restore, "/a.txt")
            .await
            .unwrap()
            .body;
        let chunk = body.next().await.map(|chunk| chunk.unwrap().to_vec());
        let (release, blocker) = hold_the_blocking_thread().await;

        let end = tokio::spawn({
            let restore = Arc::clone(&restore);
            let scratch = Arc::clone(&scratch);
            async move {
                let end = body.next().await.map(drop);
                (
                    end,
                    restore.slots.available_permits(),
                    entries(&scratch).len(),
                )
            }
        });
        // An end that the removal of the directory does not hold back comes in this time.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let ended_before_the_removal = end.is_finished();
        release.send(()).unwrap();
        blocker.await.unwrap();
        let at_the_end = end.await.unwrap();

        // The body removes its directory and gives its slot back before it ends, so the next
        // read of a client that read the body to its end finds the slot.
        assert_eq!(chunk, Some(b"saved".to_vec()));
        assert!(!ended_before_the_removal);
        assert_eq!(at_the_end, (None, 1, 0));
    });
}

#[test]
async fn a_read_whose_client_stops_to_read_gives_its_slot_back_after_the_idle_timeout() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let chunk = golem_common::model::filesystem::FILE_READ_CHUNK_SIZE;
    let saved = vec![7u8; 10 * chunk];
    let idle_timeout = Duration::from_millis(400);
    let restore = CaptureRestore::with_idle_timeout(
        &[("a.txt", &saved)],
        &record(&[], serde_json::json!([]), serde_json::json!([])),
        1,
        idle_timeout,
    );

    // A client that reads every 100 ms reads for longer than the timeout and keeps its slot: the
    // timeout bounds each wait for the next read, not the whole read.
    let started = tokio::time::Instant::now();
    let mut body = read(&store, &scratch, &restore, "/a.txt")
        .await
        .unwrap()
        .body;
    let mut read_on = Vec::new();
    while let Some(next) = body.next().await {
        read_on.extend_from_slice(&next.unwrap());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(started.elapsed() > 2 * idle_timeout);
    assert_eq!(read_on, saved);

    // A client that stops to read gives its slot back to the next read.
    let mut stalled = read(&store, &scratch, &restore, "/a.txt")
        .await
        .unwrap()
        .body;
    assert_eq!(stalled.next().await.unwrap().unwrap().len(), chunk);
    let busy_at_once = read(&store, &scratch, &restore, "/a.txt").await.map(drop);
    let mut next_read = read(&store, &scratch, &restore, "/a.txt").await;
    for _ in 0..500 {
        if !matches!(
            next_read,
            Err(SnapshotReadFailure::Read(FileReadError::Busy))
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        next_read = read(&store, &scratch, &restore, "/a.txt").await;
    }
    assert_eq!(
        busy_at_once,
        Err(SnapshotReadFailure::Read(FileReadError::Busy))
    );
    assert_eq!(content(next_read.unwrap()).await, Ok(saved));
    // The stalled body, which the client still holds, keeps neither its directory nor its file
    // open, so its disk space is free as well.
    assert_eq!(entries(&scratch), Vec::<std::ffi::OsString>::new());
    #[cfg(target_os = "linux")]
    assert_eq!(open_files_below(scratch.path().as_path()), 0);

    // The stalled body does not give the rest of the file: it ends with `Busy`.
    assert_eq!(
        stalled.next().await.map(|next| next.map(drop)),
        Some(Err(FileReadError::Busy))
    );
    assert!(stalled.next().await.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn a_read_stopped_during_its_file_read_closes_its_file_after_the_idle_timeout() {
    one_blocking_thread().block_on(async {
        let store = InitialFileStore::new().await;
        let scratch = scratch_directory().await;
        let restore = CaptureRestore::with_idle_timeout(
            &[("a.txt", b"saved")],
            &record(&[], serde_json::json!([]), serde_json::json!([])),
            1,
            Duration::from_millis(300),
        );
        let mut body = read(&store, &scratch, &restore, "/a.txt")
            .await
            .unwrap()
            .body;
        let (release, blocker) = hold_the_blocking_thread().await;

        // The client asks once, while the read of the file waits for the blocking thread, and
        // then stops to poll the body, which it keeps.
        let asked = futures::poll!(body.next());
        release.send(()).unwrap();
        blocker.await.unwrap();
        let mut state = (0, 1, 1);
        for _ in 0..500 {
            state = (
                restore.slots.available_permits(),
                entries(&scratch).len(),
                open_files_below(scratch.path().as_path()),
            );
            if state == (1, 0, 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The read gives back its slot, its directory and its open file, so a body that stopped
        // during a read of its file keeps no disk space.
        assert!(asked.is_pending());
        assert_eq!(state, (1, 0, 0));
        drop(body);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_read_whose_body_ends_after_the_idle_timeout_gives_its_slot_back_before_the_end() {
    one_blocking_thread().block_on(async {
        let store = InitialFileStore::new().await;
        let scratch = scratch_directory().await;
        let restore = CaptureRestore::with_idle_timeout(
            &[("a.txt", b"saved")],
            &record(&[], serde_json::json!([]), serde_json::json!([])),
            1,
            Duration::from_millis(300),
        );
        let mut body = read(&store, &scratch, &restore, "/a.txt")
            .await
            .unwrap()
            .body;
        let chunk = body.next().await.map(|chunk| chunk.unwrap().to_vec());
        let open_after_the_chunk = open_files_below(scratch.path().as_path());
        let (release, blocker) = hold_the_blocking_thread().await;

        // The read closes its file only when the idle timeout passed, before the removal of the
        // directory, which waits for the blocking thread. So a closed file shows that the timeout
        // started the clean-up while the read still holds its slot and its directory.
        let mut open = open_after_the_chunk;
        for _ in 0..500 {
            open = open_files_below(scratch.path().as_path());
            if open == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let while_removing = (restore.slots.available_permits(), entries(&scratch).len());
        // The body asks for its end while the removal waits, and gets no end before the removal.
        let end_while_removing = futures::poll!(body.next()).map(|end| end.map(drop));
        release.send(()).unwrap();
        blocker.await.unwrap();
        let end = match end_while_removing {
            std::task::Poll::Ready(end) => end,
            std::task::Poll::Pending => body.next().await.map(drop),
        };
        let at_the_end = (restore.slots.available_permits(), entries(&scratch).len());

        // The body read the whole file, so it ends without an error, and only after the read gave
        // its slot back, as a body that ends before the idle timeout does.
        assert_eq!(chunk, Some(b"saved".to_vec()));
        assert_eq!((open_after_the_chunk, open), (1, 0));
        assert_eq!(while_removing, (0, 1));
        assert!(end_while_removing.is_pending());
        assert_eq!(end, None);
        assert_eq!(at_the_end, (1, 0));
    });
}

#[test]
fn a_dropped_read_gives_its_slot_back_after_its_directory_is_removed() {
    one_blocking_thread().block_on(async {
        let store = InitialFileStore::new().await;
        let scratch = scratch_directory().await;
        let restore = CaptureRestore::new(
            &[("a.txt", b"saved")],
            &record(&[], serde_json::json!([]), serde_json::json!([])),
            1,
        );
        let response = read(&store, &scratch, &restore, "/a.txt").await.unwrap();
        let (release, blocker) = hold_the_blocking_thread().await;

        drop(response);
        // A slot that the drop gave back at once would be free in this time.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let while_removing = (restore.slots.available_permits(), entries(&scratch).len());
        release.send(()).unwrap();
        blocker.await.unwrap();
        let mut after_removal = (0, 0);
        for _ in 0..500 {
            after_removal = (restore.slots.available_permits(), entries(&scratch).len());
            if after_removal.0 == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The slot comes back only after the directory is gone, so the slots bound the
        // directories on disk.
        assert_eq!(while_removing, (0, 1));
        assert_eq!(after_removal, (1, 0));
    });
}

#[test]
async fn a_shutdown_waits_for_a_snapshot_read_dropped_before_its_head() {
    let store = InitialFileStore::new().await;
    let filesystems = crate::services::agent_filesystem::AgentFilesystems::new(
        &crate::services::golem_config::FilesystemStorageConfig::default(),
        Arc::clone(&store.service),
    )
    .await
    .unwrap();
    let restore = CaptureRestore::new(
        &[("a.txt", b"saved")],
        &record(&[], serde_json::json!([]), serde_json::json!([])),
        1,
    );
    let held = restore.hold_next_restore();

    {
        let dropped = filesystems.read_snapshot_file(
            store.environment_id,
            Arc::clone(&restore),
            FileReadSource::Snapshot {
                index: OplogIndex::from_u64(7),
            },
            "/a.txt",
            FileByteSelection::Full,
        );
        tokio::pin!(dropped);
        tokio::select! {
            result = &mut dropped => panic!("the held read ended: {:?}", result.map(drop)),
            started = held.started => started.unwrap(),
        }
    }
    let shut_down = filesystems.shut_down();
    tokio::pin!(shut_down);
    let ended_while_held =
        match tokio::time::timeout(Duration::from_millis(500), &mut shut_down).await {
            Ok(result) => Some(result.map_err(|error| error.to_string())),
            Err(_) => None,
        };
    held.release.send(()).unwrap();
    let written = held.written.await.unwrap();
    if ended_while_held.is_none() {
        shut_down.await.unwrap();
    }

    // The dropped read still works in the scratch directory, so the shutdown waits for it.
    assert_eq!(ended_while_held, None);
    assert_eq!(written, Ok(SavedEntry::File));
}

#[test]
async fn a_shutdown_waits_for_a_snapshot_listing_dropped_before_it_ends() {
    let mut ended_while_held = Vec::new();
    for hold_listing in [false, true] {
        let store = InitialFileStore::new().await;
        let filesystems = crate::services::agent_filesystem::AgentFilesystems::new(
            &crate::services::golem_config::FilesystemStorageConfig::default(),
            Arc::clone(&store.service),
        )
        .await
        .unwrap();
        let restore = CaptureRestore::new(
            &[("a.txt", b"saved")],
            &record(&[], serde_json::json!([]), serde_json::json!([])),
            1,
        );
        // The listing restores the record first, and then lists the directory.
        let (started, release) = if hold_listing {
            restore.hold_next_listing()
        } else {
            let held = restore.hold_next_restore();
            let (released_sender, released) = oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = released.await;
                let _ = held.release.send(());
            });
            (held.started, released_sender)
        };

        {
            let dropped = filesystems.list_snapshot_directory(Arc::clone(&restore), "/");
            tokio::pin!(dropped);
            tokio::select! {
                result = &mut dropped => panic!("the held listing ended: {result:?}"),
                started = started => started.unwrap(),
            }
        }
        let shut_down = filesystems.shut_down();
        tokio::pin!(shut_down);
        let ended = match tokio::time::timeout(Duration::from_millis(500), &mut shut_down).await {
            Ok(result) => Some(result.map_err(|error| error.to_string())),
            Err(_) => None,
        };
        release.send(()).unwrap();
        if ended.is_none() {
            shut_down.await.unwrap();
        }
        ended_while_held.push((hold_listing, ended));
    }

    // The dropped listing still works in the scratch directory, so the shutdown waits for it
    // while it restores the record and while it lists the directory.
    assert_eq!(ended_while_held, vec![(false, None), (true, None)]);
}

/// Lists `path` from the snapshot that `restore` gives.
async fn list(
    scratch: &HostDirectory,
    restore: &Arc<CaptureRestore>,
    path: &str,
) -> Result<GetFileSystemNodeResult, SnapshotReadFailure> {
    list_snapshot_directory((), scratch.path(), Arc::clone(restore), path).await
}

/// What a test checks of a listed node: the name, the size and the permissions of a file, and
/// whether the node has the time 0.
type ListedNode = (String, Option<(u64, AgentFilePermissions)>, bool);

fn listed_node(node: &ComponentFileSystemNode) -> ListedNode {
    (
        node.name.clone(),
        match node.details {
            ComponentFileSystemNodeDetails::File { permissions, size } => Some((size, permissions)),
            ComponentFileSystemNodeDetails::Directory => None,
        },
        node.last_modified == std::time::SystemTime::UNIX_EPOCH,
    )
}

#[test]
async fn a_listing_gives_the_saved_capture_and_each_listed_file_reads() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let left_out = store
        .declare("/left-out.txt", AgentFilePermissions::ReadOnly, b"declared")
        .await;
    let restore = CaptureRestore::new(
        &[("a.txt", b"saved"), ("dir/b.txt", b"other")],
        &record(
            &[&left_out],
            serde_json::json!(["left-out.txt"]),
            serde_json::json!([{ "first": "a.txt", "others": ["linked/a.txt"] }]),
        ),
        1,
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink("a.txt", restore.capture.path().join("tree/link")).unwrap();
    let file = |name: &str, size| {
        (
            name.to_string(),
            Some((size, AgentFilePermissions::ReadWrite)),
            false,
        )
    };

    let mut found = Vec::new();
    let mut listed_files = Vec::new();
    for path in [
        "/",
        "/dir",
        "/linked",
        "/a.txt",
        "/left-out.txt",
        "/linked/a.txt",
        "/missing",
        "/left-out.txt/x",
        "/link",
    ] {
        let listed = match list(&scratch, &restore, path).await.unwrap() {
            GetFileSystemNodeResult::Ok(nodes) => {
                for node in &nodes {
                    if let ComponentFileSystemNodeDetails::File { size, .. } = node.details {
                        let parent = path.trim_end_matches('/');
                        listed_files.push((format!("{parent}/{}", node.name), size));
                    }
                }
                Some(nodes.iter().map(listed_node).collect::<Vec<_>>())
            }
            GetFileSystemNodeResult::File(node) => Some(vec![listed_node(&node)]),
            GetFileSystemNodeResult::NotFound => None,
        };
        found.push((path, listed));
    }
    let mut reads = Vec::new();
    for (path, size) in &listed_files {
        let response = read(&store, &scratch, &restore, path).await.unwrap();
        let read_size = match &response.head {
            FileReadHead::File(metadata) => Some(metadata.total_size),
            _ => None,
        };
        // The read of the body to its end gives the slot back for the next read.
        let content_size = content(response).await.ok().map(|bytes| bytes.len() as u64);
        assert_eq!(content_size, read_size, "{path}");
        reads.push((path.as_str(), read_size, Some(*size)));
    }

    assert_eq!(
        found,
        vec![
            // The symlink is left out, the left-out file comes from its declaration without a
            // saved time, and the other name of a file makes its directory.
            (
                "/",
                Some(vec![
                    file("a.txt", 5),
                    ("dir".to_string(), None, false),
                    (
                        "left-out.txt".to_string(),
                        Some((8, AgentFilePermissions::ReadOnly)),
                        true
                    ),
                    ("linked".to_string(), None, true),
                ])
            ),
            ("/dir", Some(vec![file("b.txt", 5)])),
            // The other name of a file with more than one name has the node of its first name.
            ("/linked", Some(vec![file("a.txt", 5)])),
            ("/a.txt", Some(vec![file("a.txt", 5)])),
            (
                "/left-out.txt",
                Some(vec![(
                    "left-out.txt".to_string(),
                    Some((8, AgentFilePermissions::ReadOnly)),
                    true
                )])
            ),
            ("/linked/a.txt", Some(vec![file("a.txt", 5)])),
            ("/missing", None),
            // A file that the record names is no directory.
            ("/left-out.txt/x", None),
            ("/link", None),
        ]
    );
    // Each file that a listing gives reads from the same capture with the listed size.
    assert_eq!(
        reads
            .iter()
            .map(|(path, read, _)| (*path, *read))
            .collect::<Vec<_>>(),
        reads
            .iter()
            .map(|(path, _, listed)| (*path, *listed))
            .collect::<Vec<_>>()
    );
    assert_eq!(listed_files.len(), 4, "{listed_files:?}");
}

#[test]
async fn a_listing_gives_each_name_in_its_escaped_form() {
    let scratch = scratch_directory().await;
    let restore = CaptureRestore::new(
        &[
            ("logs/two\nlines.log", b"a"),
            ("logs/back\\slash.log", b"b"),
            ("logs/a*b.log", b"c"),
            ("logs/*", b"d"),
        ],
        &record(
            &[],
            serde_json::json!([]),
            serde_json::json!([{
                "first": "logs/two\nlines.log",
                "others": ["logs/tab\there.log", "new\u{85}dir/x.log"]
            }]),
        ),
        1,
    );
    #[cfg(unix)]
    for name in [&b"bad\xff.log"[..], b"bad\xfe.log"] {
        use std::os::unix::ffi::OsStrExt;
        let path = restore.capture.path().join("tree/logs");
        std::fs::write(path.join(std::ffi::OsStr::from_bytes(name)), b"e").unwrap();
    }
    let mut names = Vec::new();
    for path in ["/", "/logs", "/logs/*"] {
        names.push(match list(&scratch, &restore, path).await.unwrap() {
            GetFileSystemNodeResult::Ok(nodes) => nodes.into_iter().map(|node| node.name).collect(),
            GetFileSystemNodeResult::File(node) => vec![node.name],
            GetFileSystemNodeResult::NotFound => Vec::new(),
        });
    }

    let mut logs = vec![
        "\\*",
        "a\\*b.log",
        "back\\\\slash.log",
        "tab\\there.log",
        "two\\nlines.log",
    ];
    if cfg!(unix) {
        // Two names that are not UTF-8 stay apart.
        logs.splice(3..3, ["bad\\xfe.log", "bad\\xff.log"]);
    }
    assert_eq!(
        names,
        vec![
            vec!["logs".to_string(), "new\\xc2\\x85dir".to_string()],
            logs.into_iter().map(String::from).collect(),
            vec!["\\*".to_string()],
        ]
    );
}

#[test]
async fn a_listing_and_a_read_take_the_raw_name_and_refuse_a_noncanonical_path() {
    let store = InitialFileStore::new().await;
    let scratch = scratch_directory().await;
    let restore = CaptureRestore::new(
        &[
            ("logs/ordinary.log", b"saved"),
            ("logs/two\nlines.log", b"two"),
            ("logs/back\\slash.log", b"back"),
            ("logs/del\u{7f}\u{85}.log", b"del"),
        ],
        &record(
            &[],
            serde_json::json!([]),
            serde_json::json!([{ "first": "logs/ordinary.log", "others": ["bad\ndir/x.log"] }]),
        ),
        1,
    );
    let refused_paths = [
        "/logs/../logs/ordinary.log",
        "/logs//ordinary.log",
        "/logs/./x",
        "/a\0b",
    ];

    let mut listed = Vec::new();
    for path in [
        "/bad\ndir",
        "/logs/two\nlines.log",
        "/logs/back\\slash.log",
        "/logs/del\u{7f}\u{85}.log",
    ] {
        let names = match list(&scratch, &restore, path).await.unwrap() {
            GetFileSystemNodeResult::Ok(nodes) => nodes.into_iter().map(|node| node.name).collect(),
            GetFileSystemNodeResult::File(node) => vec![node.name],
            GetFileSystemNodeResult::NotFound => Vec::new(),
        };
        listed.push((path, names));
    }
    let mut contents = Vec::new();
    for path in [
        "/logs/two\nlines.log",
        "/logs/back\\slash.log",
        "/logs/del\u{7f}\u{85}.log",
        "/bad\ndir/x.log",
    ] {
        let response = read(&store, &scratch, &restore, path).await.unwrap();
        contents.push((path, content(response).await.unwrap()));
    }
    let mut refused = Vec::new();
    for path in refused_paths {
        refused.push((
            path,
            list(&scratch, &restore, path).await.map(drop),
            read(&store, &scratch, &restore, path).await.map(drop),
        ));
    }

    // The path of a read and a listing is the raw path, which the worker service unescaped.
    assert_eq!(
        listed,
        vec![
            ("/bad\ndir", vec!["x.log".to_string()]),
            ("/logs/two\nlines.log", vec!["two\\nlines.log".to_string()]),
            (
                "/logs/back\\slash.log",
                vec!["back\\\\slash.log".to_string()]
            ),
            (
                "/logs/del\u{7f}\u{85}.log",
                vec!["del\\x7f\\xc2\\x85.log".to_string()]
            ),
        ]
    );
    assert_eq!(
        contents,
        vec![
            ("/logs/two\nlines.log", b"two".to_vec()),
            ("/logs/back\\slash.log", b"back".to_vec()),
            ("/logs/del\u{7f}\u{85}.log", b"del".to_vec()),
            ("/bad\ndir/x.log", b"saved".to_vec()),
        ]
    );
    let invalid = || Err(SnapshotReadFailure::Read(FileReadError::InvalidTarget));
    assert_eq!(
        refused,
        refused_paths
            .into_iter()
            .map(|path| (path, invalid(), invalid()))
            .collect::<Vec<_>>()
    );
}

#[test]
async fn a_listing_dropped_before_it_ends_keeps_its_slot_and_directory_until_its_restore_ends() {
    let scratch = scratch_directory().await;
    let restore = CaptureRestore::new(
        &[("a.txt", b"saved")],
        &record(&[], serde_json::json!([]), serde_json::json!([])),
        1,
    );
    // The listing restores the record first, as a read does.
    let held = restore.hold_next_restore();

    {
        let dropped = list(&scratch, &restore, "/");
        tokio::pin!(dropped);
        tokio::select! {
            result = &mut dropped => panic!("the held listing ended: {:?}", result.map(drop)),
            started = held.started => started.unwrap(),
        }
    }
    let while_held = list(&scratch, &restore, "/").await.map(drop);
    // A directory that went with the caller would go away in this time.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let directories_while_held = entries(&scratch).len();
    held.release.send(()).unwrap();
    let written = held.written.await.unwrap();
    let mut after_release = list(&scratch, &restore, "/").await;
    for _ in 0..500 {
        if !matches!(
            after_release,
            Err(SnapshotReadFailure::Read(FileReadError::Busy))
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        after_release = list(&scratch, &restore, "/").await;
    }
    let mut left = Vec::new();
    for _ in 0..500 {
        left = entries(&scratch);
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        while_held,
        Err(SnapshotReadFailure::Read(FileReadError::Busy))
    );
    assert_eq!(directories_while_held, 1);
    assert_eq!(written, Ok(SavedEntry::File));
    assert!(
        matches!(&after_release, Ok(GetFileSystemNodeResult::Ok(nodes)) if nodes.len() == 1),
        "{after_release:?}"
    );
    assert_eq!(left, Vec::<std::ffi::OsString>::new());
}

#[test]
async fn a_listing_asks_the_store_once_for_each_directory() {
    let scratch = scratch_directory().await;
    let others = (0..20)
        .map(|index| format!("linked/{index:02}.txt"))
        .collect::<Vec<_>>();
    let restore = CaptureRestore::new(
        &[
            ("a.txt", b"saved"),
            ("b.txt", b"other content"),
            ("nested/a.txt", b"nested content"),
        ],
        &record(
            &[],
            serde_json::json!([]),
            serde_json::json!([
                { "first": "a.txt", "others": others[..10] },
                { "first": "b.txt", "others": others[10..] },
                { "first": "nested/a.txt", "others": ["linked/nested.txt"] },
            ]),
        ),
        1,
    );

    let listed = list(&scratch, &restore, "/linked").await.unwrap();
    let mut store_listings = restore.listed.lock().unwrap().clone();
    // The directories of the first names have no order between them.
    store_listings[1..].sort();

    let GetFileSystemNodeResult::Ok(nodes) = listed else {
        panic!("{listed:?}");
    };
    assert_eq!(
        nodes
            .iter()
            .map(|node| (node.name.as_str(), listed_node(node).1))
            .collect::<Vec<_>>(),
        others
            .iter()
            .enumerate()
            .map(|(index, other)| (
                other.strip_prefix("linked/").unwrap(),
                // Each other name has the size of its own first name.
                Some((
                    if index < 10 { 5 } else { 13 },
                    AgentFilePermissions::ReadWrite
                ))
            ))
            .chain([("nested.txt", Some((14, AgentFilePermissions::ReadWrite)))])
            .collect::<Vec<_>>()
    );
    // The other names of the saved files come from one listing of each directory of the files.
    assert_eq!(
        store_listings,
        vec![
            PathBuf::from("tree/linked"),
            PathBuf::from("tree"),
            PathBuf::from("tree/nested")
        ]
    );
}
