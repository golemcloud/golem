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

//! Reads one file of an agent filesystem from a filesystem snapshot, as the capture saved it,
//! without a restore of the whole tree.

use super::baseline::{CaptureRecord, RECORD_FILE, TREE_DIRECTORY};
use crate::filesystem::host_directories::{HostDirectory, HostPath};
use crate::filesystem_snapshot::{SavedEntry, SavedListing, SavedNode, SavedNodeKind};
use crate::services::file_loader::FileLoader;
use bytes::Bytes;
use futures::StreamExt as _;
use golem_common::model::component::AgentFilePermissions;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::filesystem::{
    FILE_READ_CHUNK_SIZE, FileByteSelection, FileReadError, FileReadExtent, FileReadHead,
    FileReadMetadata, FileReadSource, validate_file_read_path,
};
use golem_service_base::model::{
    ComponentFileSystemNode, ComponentFileSystemNodeDetails, FileReadResponse,
    GetFileSystemNodeResult,
};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::OwnedSemaphorePermit;

/// Writes one regular file of the saved capture directory into an empty host directory, as
/// [`crate::filesystem_snapshot::FilesystemSnapshotStore::restore_file`] does. The path is
/// relative to the capture directory, which holds `tree/` and `record.json`.
pub(crate) trait RestoreFile: Send + Sync {
    /// Takes a slot of the reads of one file for one read, or gives `None` when every slot is
    /// taken. The read holds the slot until its body ends or drops, or until its body waits
    /// longer than [`Self::read_idle_timeout`] for its next read.
    fn try_read_slot(&self) -> Option<OwnedSemaphorePermit>;

    /// How long the body of a read may wait for its next read. After this time without a read, the
    /// body gives its directory and its slot back, and its next read gives `Busy`.
    fn read_idle_timeout(&self) -> Duration;

    fn restore_file(
        &self,
        path: &Path,
        into: &Path,
    ) -> impl Future<Output = Result<SavedEntry, anyhow::Error>> + Send;

    /// Tells what the path names in the saved capture directory, as
    /// [`crate::filesystem_snapshot::FilesystemSnapshotStore::list_directory`] does.
    fn list_directory(
        &self,
        path: &Path,
    ) -> impl Future<Output = Result<SavedListing, anyhow::Error>> + Send;
}

/// Why a read from a filesystem snapshot gives no response.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SnapshotReadFailure {
    /// The read fails with this error.
    Read(FileReadError),
    /// The store could not restore the record or the file of the snapshot. A start of the agent
    /// cannot restore the snapshot either.
    Restore,
}

impl From<FileReadError> for SnapshotReadFailure {
    fn from(error: FileReadError) -> Self {
        Self::Read(error)
    }
}

/// Reads the file at the guest path `path` from the filesystem snapshot that `snapshot` restores,
/// whose record is at the oplog index of `source`.
///
/// The read gives the file as the capture saved it: `tree/`, with the other names of each file
/// with more than one name, and each read-only declared file that the tree leaves out, from the
/// initial-file cache, as the record names them. A start of a later component revision installs
/// the initial files of that revision after the restore; the read does not. A left-out file has no
/// saved modification time.
///
/// The read takes a slot of the reads first, and gives `Busy` when every slot is taken. The read
/// writes into a new directory below `scratch`. The slot and the directory go away when the body
/// ends or drops. A restore of the store runs on when its caller drops, so a task of its own finds
/// the file and holds the slot and the directory until then, also when the caller of the read
/// drops before the head. The task also holds `work` until it opened the file, so the owner of
/// `scratch` can wait for the work in it. A failure of the store, and a record that a start cannot
/// use, give `Restore`. A failure of the cache or of the scratch directory gives `Storage`.
pub(crate) async fn read_snapshot_file<Restore: RestoreFile + 'static>(
    work: impl Send + 'static,
    scratch: &HostPath,
    loader: Arc<FileLoader>,
    environment_id: EnvironmentId,
    snapshot: Arc<Restore>,
    source: FileReadSource,
    path: &str,
    selection: FileByteSelection,
) -> Result<FileReadResponse, SnapshotReadFailure> {
    validate_file_read_path(path)?;
    selection.validate()?;
    let slot = snapshot.try_read_slot().ok_or(FileReadError::Busy)?;
    let idle_timeout = snapshot.read_idle_timeout();
    let relative = PathBuf::from(&path[1..]);
    let scratch = scratch.clone();
    tokio::spawn(async move {
        let _work = work;
        let directory =
            ScratchDirectory::create(&scratch, slot, "make the directory of a snapshot read")
                .await?;
        match find(&directory, &loader, environment_id, &*snapshot, &relative).await {
            Ok(found) => respond(found, source, selection, directory, idle_timeout).await,
            Err(failure) => {
                directory.discard().await;
                Err(failure)
            }
        }
    })
    .await
    .map_err(|error| storage("find the file of a snapshot read", error))?
}

/// The response of a read that found `found`. The body holds `hold` until it ends or drops, or
/// until it waits `idle_timeout` for its next read.
async fn respond(
    found: Found,
    source: FileReadSource,
    selection: FileByteSelection,
    hold: ScratchDirectory,
    idle_timeout: Duration,
) -> Result<FileReadResponse, SnapshotReadFailure> {
    let (file, modified) = match found {
        Found::Rejected(head) => {
            hold.discard().await;
            return Ok(FileReadResponse {
                head,
                source,
                body: Box::pin(futures::stream::empty()),
            });
        }
        Found::File { path, saved_time } => {
            let file = tokio::fs::File::open(&path)
                .await
                .map_err(|error| storage("open the file of a snapshot read", error))?;
            (file, saved_time)
        }
    };
    let metadata = file
        .metadata()
        .await
        .map_err(|error| storage("read the metadata of a snapshot read", error))?;
    let head = FileReadMetadata {
        total_size: metadata.len(),
        selection: selection.resolve(metadata.len())?,
        modified_at: modified
            .then(|| metadata.modified().ok())
            .flatten()
            .and_then(|time| jiff::Timestamp::try_from(time).ok()),
    };
    let (offset, length) = match head.selection {
        FileReadExtent::Selected { offset, length } => (offset, length),
        FileReadExtent::Unsatisfiable => (0, 0),
    };
    Ok(FileReadResponse {
        head: FileReadHead::File(head),
        source,
        body: body(file, offset, length, hold, idle_timeout),
    })
}

/// What a read finds at a guest path.
enum Found {
    /// The path names no regular file.
    Rejected(FileReadHead),
    /// The host file with the content of the path. `saved_time` tells whether the file holds the
    /// modification time of the save.
    File { path: PathBuf, saved_time: bool },
}

/// Finds the file of the guest path `relative` in the capture.
async fn find(
    directory: &ScratchDirectory,
    loader: &FileLoader,
    environment_id: EnvironmentId,
    snapshot: &impl RestoreFile,
    relative: &Path,
) -> Result<Found, SnapshotReadFailure> {
    if relative.as_os_str().is_empty() {
        return Ok(Found::Rejected(FileReadHead::NotRegular));
    }
    let record = read_record(directory, snapshot).await?;
    // The record indexed once, so the work of a read grows linearly with the size of the record.
    let mut firsts = HashMap::<&Path, &Path>::new();
    for group in &record.link_groups {
        for other in &group.others {
            firsts.entry(&**other).or_insert(&*group.first);
        }
    }
    let left_out = record
        .left_out
        .iter()
        .map(|left_out| &**left_out)
        .collect::<HashSet<_>>();
    // A name above the path that the record makes a file is no directory.
    if relative
        .ancestors()
        .skip(1)
        .any(|ancestor| left_out.contains(ancestor) || firsts.contains_key(ancestor))
    {
        return Ok(Found::Rejected(FileReadHead::NotRegular));
    }
    if left_out.contains(relative) {
        // `read_record` checked that a read-only declaration of the record has the path.
        let declared = record
            .initial_files
            .iter()
            .chain(record.provisioned_files.iter())
            .find(|file| {
                file.permissions == AgentFilePermissions::ReadOnly
                    && Path::new(&file.path.to_rel_string()) == relative
            })
            .ok_or(SnapshotReadFailure::Restore)?;
        let loaded = loader
            .get_source(environment_id, declared.content_hash, declared.size)
            .await
            .map_err(|error| storage("load a left-out initial file", error))?;
        let path = directory.path().join("left-out");
        tokio::fs::copy(loaded.path().as_path(), &path)
            .await
            .map_err(|error| storage("copy a left-out initial file", error))?;
        return Ok(Found::File {
            path,
            saved_time: false,
        });
    }
    let saved = firsts.get(relative).copied().unwrap_or(relative);
    let into = directory.path().join("file");
    tokio::fs::create_dir(&into)
        .await
        .map_err(|error| storage("make the directory of a snapshot file", error))?;
    let entry = snapshot
        .restore_file(&Path::new(TREE_DIRECTORY).join(saved), &into)
        .await
        .map_err(|error| restore_failure("restore a file of a filesystem snapshot", error))?;
    Ok(match entry {
        SavedEntry::File => Found::File {
            path: into.join(saved.file_name().unwrap_or_default()),
            saved_time: true,
        },
        SavedEntry::Absent => Found::Rejected(FileReadHead::Absent),
        SavedEntry::Symlink => Found::Rejected(FileReadHead::Symlink),
        SavedEntry::NotRegular => Found::Rejected(FileReadHead::NotRegular),
    })
}

/// Reads the record of the capture. A record that a start cannot use, as `CaptureRecord::read`
/// and the check of the left-out paths decide, gives `Restore`, as a failure of the store does.
async fn read_record(
    directory: &ScratchDirectory,
    snapshot: &impl RestoreFile,
) -> Result<CaptureRecord, SnapshotReadFailure> {
    let into = directory.path().join("record");
    tokio::fs::create_dir(&into)
        .await
        .map_err(|error| storage("make the directory of a snapshot record", error))?;
    match snapshot
        .restore_file(Path::new(RECORD_FILE), &into)
        .await
        .map_err(|error| restore_failure("restore the record of a filesystem snapshot", error))?
    {
        SavedEntry::File => {}
        other => {
            return Err(restore_failure(
                "find the record of a filesystem snapshot",
                format!("the record is {other:?}"),
            ));
        }
    }
    let bytes = tokio::fs::read(into.join(RECORD_FILE))
        .await
        .map_err(|error| storage("read the record of a filesystem snapshot", error))?;
    let record: CaptureRecord = serde_json::from_slice(&bytes)
        .map_err(|error| restore_failure("decode the record of a filesystem snapshot", error))?;
    // A start refuses a record that leaves out a path without a read-only declaration.
    let read_only = record
        .initial_files
        .iter()
        .chain(record.provisioned_files.iter())
        .filter(|file| file.permissions == AgentFilePermissions::ReadOnly)
        .map(|file| PathBuf::from(file.path.to_rel_string()))
        .collect::<HashSet<_>>();
    match record
        .left_out
        .iter()
        .find(|left_out| !read_only.contains(&***left_out))
    {
        Some(path) => Err(restore_failure(
            "check the record of a filesystem snapshot",
            format!(
                "the record leaves out {} without a read-only declaration",
                path.display()
            ),
        )),
        None => Ok(record),
    }
}

/// Lists the guest path `path` in the filesystem snapshot that `snapshot` restores: the entries
/// of a directory, or the node of a regular file.
///
/// The listing gives the capture as it was saved, as [`read_snapshot_file`] reads it, so a read
/// of each file that the listing gives finds the file. A directory has its regular files and its
/// directories from `tree/`, the other names of each file with more than one name, and each
/// read-only declared file that the tree leaves out, as the record names them. A directory that
/// only such a name makes is a directory too. The listing leaves out symlinks and the other kinds
/// of entries, which a read refuses. A path that names none of these, or that is below a file,
/// gives `NotFound`. An entry without a saved modification time, such as a left-out file, has the
/// time 0.
///
/// The listing takes a slot of the reads and a new directory below `scratch`, and holds `work`,
/// as a read does until it has opened its file. A task of its own holds them until the listing
/// ends, also when the caller drops it. A failure of the store, and a record that a start cannot
/// use, give `Restore`.
pub(crate) async fn list_snapshot_directory<Restore: RestoreFile + 'static>(
    work: impl Send + 'static,
    scratch: &HostPath,
    snapshot: Arc<Restore>,
    path: &str,
) -> Result<GetFileSystemNodeResult, SnapshotReadFailure> {
    let relative = PathBuf::from(path.strip_prefix('/').ok_or(FileReadError::InvalidTarget)?);
    let slot = snapshot.try_read_slot().ok_or(FileReadError::Busy)?;
    let scratch = scratch.clone();
    tokio::spawn(async move {
        let _work = work;
        let directory =
            ScratchDirectory::create(&scratch, slot, "make the directory of a snapshot listing")
                .await?;
        let listed = async {
            let record = read_record(&directory, &*snapshot).await?;
            list(&record, &*snapshot, &relative).await
        }
        .await;
        directory.discard().await;
        listed
    })
    .await
    .map_err(|error| storage("list a directory of a snapshot", error))?
}

/// Lists the guest path `relative` in the capture of `record`.
async fn list(
    record: &CaptureRecord,
    snapshot: &impl RestoreFile,
    relative: &Path,
) -> Result<GetFileSystemNodeResult, SnapshotReadFailure> {
    // The names that the record gives and the tree leaves out, with the saved name of each.
    let named = record
        .left_out
        .iter()
        .map(|left_out| (&**left_out, None))
        .chain(record.link_groups.iter().flat_map(|group| {
            group
                .others
                .iter()
                .map(|other| (&**other, Some(&*group.first)))
        }))
        .collect::<Vec<_>>();
    if relative
        .ancestors()
        .skip(1)
        .any(|ancestor| named.iter().any(|(path, _)| *path == ancestor))
    {
        return Ok(GetFileSystemNodeResult::NotFound);
    }
    let mut saved = SavedFiles::new(record, snapshot);
    if let Some((_, first)) = named.iter().find(|(path, _)| *path == relative) {
        saved.find_firsts(*first, None).await?;
        return Ok(match saved.named_node(relative, *first)? {
            Some(node) => GetFileSystemNodeResult::File(node),
            None => GetFileSystemNodeResult::NotFound,
        });
    }
    let below = named
        .iter()
        .filter(|(path, _)| path.starts_with(relative) && *path != relative)
        .collect::<Vec<_>>();
    let firsts = below
        .iter()
        .filter(|(path, _)| path.parent() == Some(relative))
        .filter_map(|(_, first)| *first);
    let mut nodes = match tree_listing(snapshot, relative).await? {
        SavedListing::Directory(entries) => {
            saved
                .find_firsts(firsts, Some((relative, &entries[..])))
                .await?;
            entries
                .iter()
                .filter_map(|node| component_node(node, &node.name))
                .collect::<Vec<_>>()
        }
        SavedListing::File(node) => {
            return Ok(
                component_node(&node, relative.file_name().unwrap_or_default())
                    .map(GetFileSystemNodeResult::File)
                    .unwrap_or(GetFileSystemNodeResult::NotFound),
            );
        }
        SavedListing::Absent if !below.is_empty() => {
            saved.find_firsts(firsts, None).await?;
            Vec::new()
        }
        SavedListing::Absent | SavedListing::Symlink | SavedListing::NotRegular => {
            return Ok(GetFileSystemNodeResult::NotFound);
        }
    };
    let mut listed = nodes
        .iter()
        .map(|node| node.name.clone())
        .collect::<HashSet<_>>();
    for (path, first) in below {
        let Some(child) = path
            .strip_prefix(relative)
            .ok()
            .and_then(|rest| rest.components().next())
            .map(|component| component.as_os_str().to_string_lossy().to_string())
        else {
            continue;
        };
        if listed.contains(&child) {
            continue;
        }
        let node = if path.parent() == Some(relative) {
            saved.named_node(path, *first)?
        } else {
            Some(ComponentFileSystemNode {
                name: child,
                last_modified: std::time::SystemTime::UNIX_EPOCH,
                details: ComponentFileSystemNodeDetails::Directory,
            })
        };
        if let Some(node) = node {
            listed.insert(node.name.clone());
            nodes.push(node);
        }
    }
    nodes.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(GetFileSystemNodeResult::Ok(nodes))
}

/// What a listing found of the saved files: the read-only declarations of the record by path,
/// and the saved entries of the first names of the link groups that it lists.
struct SavedFiles<'a, Restore> {
    snapshot: &'a Restore,
    declarations: HashMap<PathBuf, u64>,
    firsts: HashMap<PathBuf, SavedNode>,
}

impl<'a, Restore: RestoreFile> SavedFiles<'a, Restore> {
    fn new(record: &CaptureRecord, snapshot: &'a Restore) -> Self {
        let mut declarations = HashMap::new();
        for file in record
            .initial_files
            .iter()
            .chain(record.provisioned_files.iter())
            .filter(|file| file.permissions == AgentFilePermissions::ReadOnly)
        {
            declarations
                .entry(PathBuf::from(file.path.to_rel_string()))
                .or_insert(file.size);
        }
        Self {
            snapshot,
            declarations,
            firsts: HashMap::new(),
        }
    }

    /// Finds the saved entries of the first names `firsts` with one listing of each of their
    /// directories, and keeps only those entries. `listed` is a directory that the listing has
    /// already listed, with its entries.
    async fn find_firsts(
        &mut self,
        firsts: impl IntoIterator<Item = &Path>,
        listed: Option<(&Path, &[SavedNode])>,
    ) -> Result<(), SnapshotReadFailure> {
        let mut by_directory = HashMap::<&Path, HashSet<&OsStr>>::new();
        for first in firsts {
            if let (Some(directory), Some(name)) = (first.parent(), first.file_name()) {
                by_directory.entry(directory).or_default().insert(name);
            }
        }
        for (directory, names) in by_directory {
            let fetched;
            let entries = match listed {
                Some((listed, entries)) if listed == directory => entries,
                _ => {
                    fetched = match tree_listing(self.snapshot, directory).await? {
                        SavedListing::Directory(entries) => entries,
                        _ => Box::default(),
                    };
                    &*fetched
                }
            };
            for node in entries.iter().filter(|node| names.contains(&*node.name)) {
                self.firsts
                    .insert(directory.join(&*node.name), node.clone());
            }
        }
        Ok(())
    }

    /// The node of the name `path` that the record gives: a left-out file, from its read-only
    /// declaration, or the other name of the saved file `first`, which
    /// [`Self::find_firsts`] found. `None` when the saved file is no regular file.
    fn named_node(
        &self,
        path: &Path,
        first: Option<&Path>,
    ) -> Result<Option<ComponentFileSystemNode>, SnapshotReadFailure> {
        let name = path.file_name().unwrap_or_default();
        match first {
            None => {
                // `read_record` checked that a read-only declaration of the record has the path.
                let size = *self
                    .declarations
                    .get(path)
                    .ok_or(SnapshotReadFailure::Restore)?;
                Ok(Some(ComponentFileSystemNode {
                    name: name.to_string_lossy().to_string(),
                    last_modified: std::time::SystemTime::UNIX_EPOCH,
                    details: ComponentFileSystemNodeDetails::File {
                        permissions: AgentFilePermissions::ReadOnly,
                        size,
                    },
                }))
            }
            Some(first) => Ok(self
                .firsts
                .get(first)
                .filter(|node| matches!(node.kind, SavedNodeKind::File { .. }))
                .and_then(|node| component_node(node, name))),
        }
    }
}

/// What the guest path `relative` names in `tree/`.
async fn tree_listing(
    snapshot: &impl RestoreFile,
    relative: &Path,
) -> Result<SavedListing, SnapshotReadFailure> {
    snapshot
        .list_directory(&Path::new(TREE_DIRECTORY).join(relative))
        .await
        .map_err(|error| restore_failure("list a directory of a filesystem snapshot", error))
}

/// The node of a listing for the saved entry `node` with the name `name`. `None` for an entry
/// that a read refuses: a symlink, or another kind of entry that is not a file or a directory.
fn component_node(node: &SavedNode, name: &OsStr) -> Option<ComponentFileSystemNode> {
    let details = match node.kind {
        SavedNodeKind::File { size } => ComponentFileSystemNodeDetails::File {
            permissions: if node.read_only {
                AgentFilePermissions::ReadOnly
            } else {
                AgentFilePermissions::ReadWrite
            },
            size,
        },
        SavedNodeKind::Directory => ComponentFileSystemNodeDetails::Directory,
        SavedNodeKind::Symlink | SavedNodeKind::Other => return None,
    };
    Some(ComponentFileSystemNode {
        name: name.to_string_lossy().to_string(),
        last_modified: node.modified.unwrap_or(std::time::SystemTime::UNIX_EPOCH),
        details,
    })
}

/// The body of a read of `length` bytes from `offset` of `file`. The body holds `file` and `hold`
/// until it ends or drops. A client that stops to read does not poll the body, so a task of its own
/// closes the file and ends the hold when the body waits `idle_timeout` for its next read. The next
/// read of the body then gives `Busy`, because the read gave its slot to other reads.
fn body(
    file: tokio::fs::File,
    offset: u64,
    length: u64,
    hold: ScratchDirectory,
    idle_timeout: Duration,
) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<Bytes, FileReadError>> + Send>> {
    let lease = Arc::new(std::sync::Mutex::new(Lease {
        file: Some(file),
        hold: Some(hold),
        read_at: tokio::time::Instant::now(),
    }));
    let expiry = AbortOnDrop(tokio::spawn(expire(Arc::downgrade(&lease), idle_timeout)));
    let state = Some((offset, length, lease, expiry));
    futures::stream::unfold(state, |state| async move {
        let (offset, remaining, lease, expiry) = state?;
        if remaining == 0 {
            let hold = lease.lock().unwrap().end();
            if let Some(hold) = hold {
                hold.discard().await;
            }
            return None;
        }
        let Some(mut file) = Lease::take_file(&lease) else {
            return Some((Err(FileReadError::Busy), None));
        };
        let chunk = remaining.min(FILE_READ_CHUNK_SIZE as u64) as usize;
        let read = async {
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let mut bytes = vec![0; chunk];
            file.read_exact(&mut bytes).await?;
            std::io::Result::Ok(bytes)
        }
        .await;
        match read {
            Ok(bytes) if Lease::return_file(&lease, file) => Some((
                Ok(Bytes::from(bytes)),
                Some((
                    offset + chunk as u64,
                    remaining - chunk as u64,
                    lease,
                    expiry,
                )),
            )),
            Ok(_) => Some((Err(FileReadError::Busy), None)),
            Err(error) => Some((
                Err(storage("read the file of a snapshot read", error)),
                None,
            )),
        }
    })
    .boxed()
}

/// The open file and the hold of the body of a read, and the time of its last read. A read takes
/// the file out while it reads, so an expiry during the read leaves the file to the read.
struct Lease {
    file: Option<tokio::fs::File>,
    hold: Option<ScratchDirectory>,
    read_at: tokio::time::Instant,
}

impl Lease {
    /// Takes the file for a read now, or gives `None` when the body already gave its hold back.
    fn take_file(lease: &std::sync::Mutex<Self>) -> Option<tokio::fs::File> {
        let mut lease = lease.lock().unwrap();
        lease.read_at = tokio::time::Instant::now();
        lease.hold.as_ref()?;
        lease.file.take()
    }

    /// Gives the file back after a read. Gives `false`, and closes the file, when the body gave its
    /// hold back during the read.
    fn return_file(lease: &std::sync::Mutex<Self>, file: tokio::fs::File) -> bool {
        let mut lease = lease.lock().unwrap();
        lease.read_at = tokio::time::Instant::now();
        if lease.hold.is_none() {
            return false;
        }
        lease.file = Some(file);
        true
    }

    /// Closes the file and gives the hold, if the body still has it.
    fn end(&mut self) -> Option<ScratchDirectory> {
        self.file = None;
        self.hold.take()
    }
}

/// Closes the file and ends the hold of `lease` when its body did not read for `idle_timeout`. The
/// task holds the lease weakly, so a body that drops ends its hold at once.
async fn expire(lease: Weak<std::sync::Mutex<Lease>>, idle_timeout: Duration) {
    let mut deadline = tokio::time::Instant::now() + idle_timeout;
    loop {
        tokio::time::sleep_until(deadline).await;
        let Some(lease) = lease.upgrade() else {
            return;
        };
        let mut leased = lease.lock().unwrap();
        deadline = leased.read_at + idle_timeout;
        if deadline <= tokio::time::Instant::now() {
            let hold = leased.end();
            drop(leased);
            if hold.is_some() {
                tracing::info!(
                    ?idle_timeout,
                    "A snapshot read gave its slot back, because its client did not read"
                );
            }
            return;
        }
    }
}

/// Aborts the task when the value drops.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The directory of one read or listing, with its slot. A blocking task removes the directory and
/// then gives the slot back, so the slots also bound the directories. A read or listing that ends
/// waits for that task before its end; one that its caller drops starts the task and does not
/// wait.
struct ScratchDirectory {
    directory: Option<HostDirectory>,
    slot: Option<OwnedSemaphorePermit>,
}

impl ScratchDirectory {
    /// Makes a new directory below `scratch` for the read that holds `slot`.
    async fn create(
        scratch: &HostPath,
        slot: OwnedSemaphorePermit,
        operation: &str,
    ) -> Result<Self, FileReadError> {
        let directory =
            HostDirectory::create_in(scratch, OsStr::new(&uuid::Uuid::new_v4().to_string()))
                .await
                .map_err(|error| storage(operation, error))?;
        Ok(Self {
            directory: Some(directory),
            slot: Some(slot),
        })
    }

    fn path(&self) -> &Path {
        self.directory
            .as_ref()
            .map(|directory| directory.path().as_path())
            .unwrap_or(Path::new(""))
    }

    /// Removes the directory and gives the slot back before it returns, so that the next read of
    /// the caller finds the slot. When the caller drops the wait, the removal runs on and still
    /// gives the slot back after it.
    async fn discard(mut self) {
        if let Some(removal) = self.start_removal() {
            let _ = removal.await;
        }
    }

    /// Starts the blocking task that removes the directory and then gives the slot back.
    fn start_removal(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let slot = self.slot.take();
        let directory = self.directory.take()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn_blocking(move || {
            if let Err(error) = directory.discard_blocking() {
                tracing::warn!(%error, "Failed to remove the directory of a snapshot read");
            }
            drop(slot);
        }))
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        self.start_removal();
    }
}

/// Logs the failure of the store in `operation` and gives `Restore`.
fn restore_failure(operation: &str, error: impl std::fmt::Display) -> SnapshotReadFailure {
    tracing::warn!(%error, operation, "A restore from a filesystem snapshot failed");
    SnapshotReadFailure::Restore
}

/// Logs the failure of `operation` and gives `Storage`.
fn storage(operation: &str, error: impl std::fmt::Display) -> FileReadError {
    tracing::warn!(%error, operation, "A read from a filesystem snapshot failed");
    FileReadError::Storage
}
