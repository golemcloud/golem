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

//! Reads one file of an agent filesystem from a filesystem snapshot, as a start restores it,
//! without a restore of the whole tree.

use super::baseline::{CaptureRecord, RECORD_FILE, TREE_DIRECTORY};
use super::initial_files::PathState;
use crate::filesystem::host_directories::{HostDirectory, HostPath};
use crate::filesystem_snapshot::SavedEntry;
use crate::services::file_loader::FileLoader;
use bytes::Bytes;
use futures::StreamExt as _;
use golem_common::model::component::{AgentFilePermissions, InitialAgentFile};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::filesystem::{
    FILE_READ_CHUNK_SIZE, FileByteSelection, FileReadError, FileReadExtent, FileReadHead,
    FileReadMetadata, FileReadSource, validate_file_read_path,
};
use golem_common::model::oplog::OplogIndex;
use golem_service_base::model::FileReadResponse;
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::OwnedSemaphorePermit;

/// Writes one regular file of the saved capture directory into an empty host directory, as
/// [`crate::filesystem_snapshot::FilesystemSnapshotStore::restore_file`] does. The path is
/// relative to the capture directory, which holds `tree/` and `record.json`.
pub(crate) trait RestoreFile: Send + Sync {
    /// Takes a slot of the reads of one file for one read, or gives `None` when every slot is
    /// taken. The read holds the slot until its body ends or drops.
    fn try_read_slot(&self) -> Option<OwnedSemaphorePermit>;

    fn restore_file(
        &self,
        path: &Path,
        into: &Path,
    ) -> impl Future<Output = Result<SavedEntry, anyhow::Error>> + Send;
}

/// The filesystem snapshot that a start restores.
pub(crate) struct StartSnapshot<'a, Restore> {
    /// The restore of the snapshot.
    pub(crate) restore: &'a Restore,
    /// The oplog index of the record that names the snapshot.
    pub(crate) index: OplogIndex,
    /// The initial files of the component revision at the start of the replay. The start installs
    /// them in place of the initial files that the record declares.
    pub(crate) initial_files: &'a [InitialAgentFile],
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

/// Reads the file at the guest path `path` from the filesystem snapshot that a start restores.
///
/// A start restores `tree/` and then adds what the record names: the other names of each file with
/// more than one name, and each read-only declared file that the tree leaves out, from the
/// initial-file cache. Then it installs the initial files of `snapshot` in place of the initial
/// files that the record declares, as [`super::initial_files::plan`] decides. The read finds the
/// file in the same way, and decides only the rule of `path`. Where that rule gives a conflict, the
/// read gives the file of the snapshot. So the read gives the content that a start gives at the
/// path, unless the install of the start fails at another path, or removes an initial file above
/// the path or a directory at it. A seeded initial file and a left-out file have no saved
/// modification time.
///
/// The read takes a slot of the reads first, and gives `Busy` when every slot is taken. The read
/// writes into a new directory below `scratch`. The slot and the directory go away when the body
/// ends or drops. A failure of the store, and a record that a start cannot use, give `Restore`. A
/// failure of the cache or of the scratch directory gives `Storage`.
pub(crate) async fn read_snapshot_file<Restore: RestoreFile>(
    scratch: &HostPath,
    loader: &FileLoader,
    environment_id: EnvironmentId,
    snapshot: StartSnapshot<'_, Restore>,
    path: &str,
    selection: FileByteSelection,
) -> Result<FileReadResponse, SnapshotReadFailure> {
    validate_file_read_path(path)?;
    selection.validate()?;
    let slot = snapshot
        .restore
        .try_read_slot()
        .ok_or(FileReadError::Busy)?;
    let source = FileReadSource::Snapshot {
        index: snapshot.index,
    };
    let relative = PathBuf::from(&path[1..]);
    let directory = ScratchDirectory(Some(
        HostDirectory::create_in(scratch, OsStr::new(&uuid::Uuid::new_v4().to_string()))
            .await
            .map_err(|error| storage("make the directory of a snapshot read", error))?,
    ));
    let found = find(&directory, loader, environment_id, &snapshot, &relative).await?;
    let (file, modified) = match found {
        Found::Rejected(head) => {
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
        body: body(
            file,
            offset,
            length,
            ReadHold {
                _directory: directory,
                _slot: slot,
            },
        ),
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

/// Finds the file of the guest path `relative` as a start restores it.
async fn find(
    directory: &ScratchDirectory,
    loader: &FileLoader,
    environment_id: EnvironmentId,
    snapshot: &StartSnapshot<'_, impl RestoreFile>,
    relative: &Path,
) -> Result<Found, SnapshotReadFailure> {
    if relative.as_os_str().is_empty() {
        return Ok(Found::Rejected(FileReadHead::NotRegular));
    }
    let record = read_record(directory, snapshot.restore).await?;
    let others = record
        .link_groups
        .iter()
        .flat_map(|group| {
            group
                .others
                .iter()
                .map(move |other| (&**other, &*group.first))
        })
        .collect::<Vec<_>>();
    let is_file_of_record = |path: &Path| {
        record.left_out.iter().any(|left_out| &**left_out == path)
            || others.iter().any(|(other, _)| *other == path)
    };
    // A name above the path that the record makes a file is no directory.
    if relative.ancestors().skip(1).any(is_file_of_record) {
        return Ok(Found::Rejected(FileReadHead::NotRegular));
    }
    let declared_at = |files: &'_ [InitialAgentFile]| {
        files
            .iter()
            .find(|file| Path::new(&file.path.to_rel_string()) == relative)
            .cloned()
    };
    let recorded =
        declared_at(&record.initial_files).or_else(|| declared_at(&record.provisioned_files));
    let installed =
        declared_at(snapshot.initial_files).or_else(|| declared_at(&record.provisioned_files));
    let saved = if record
        .left_out
        .iter()
        .any(|left_out| &**left_out == relative)
    {
        let declared = recorded.as_ref().ok_or(SnapshotReadFailure::Restore)?;
        Saved::LeftOut(
            load_declared(directory, loader, environment_id, declared, "left-out").await?,
        )
    } else {
        Saved::Tree(restore_saved(directory, snapshot.restore, relative, &others).await?)
    };
    if recorded == installed {
        return Ok(saved.found());
    }
    let state = saved.state(recorded.as_ref()).await?;
    Ok(match (&recorded, &installed, state) {
        (None, Some(new), PathState::Absent) | (Some(_), Some(new), PathState::InitialFile) => {
            load_declared(directory, loader, environment_id, new, "installed").await?
        }
        (Some(_), None, PathState::InitialFile) => Found::Rejected(FileReadHead::Absent),
        _ => saved.found(),
    })
}

/// What a start restores at a path before its install of initial files.
enum Saved {
    /// A read-only declared file that the tree leaves out, which is the initial file of the
    /// declaration of the record.
    LeftOut(Found),
    /// What the tree holds at the path.
    Tree(Found),
}

impl Saved {
    fn found(self) -> Found {
        match self {
            Self::LeftOut(found) | Self::Tree(found) => found,
        }
    }

    /// What the install of a start finds at the path, where the record declares `recorded`, as
    /// [`super::initial_files::initial_file_match`] decides: the initial file of `recorded` is a
    /// regular file with the declared size and content, without write permission where the
    /// declaration is read-only.
    async fn state(&self, recorded: Option<&InitialAgentFile>) -> Result<PathState, FileReadError> {
        let (path, recorded) = match (self, recorded) {
            (Self::LeftOut(_), _) => return Ok(PathState::InitialFile),
            (Self::Tree(Found::Rejected(FileReadHead::Absent)), _) => return Ok(PathState::Absent),
            (Self::Tree(Found::File { path, .. }), Some(recorded)) => (path, recorded),
            (Self::Tree(_), _) => return Ok(PathState::Other),
        };
        let metadata = tokio::fs::metadata(path)
            .await
            .map_err(|error| storage("read the metadata of a snapshot file", error))?;
        if metadata.len() != recorded.size
            || (recorded.permissions == AgentFilePermissions::ReadOnly
                && !metadata.permissions().readonly())
        {
            return Ok(PathState::Other);
        }
        let path = path.clone();
        let hash = tokio::task::spawn_blocking(move || {
            let mut hasher = blake3::Hasher::new();
            hasher.update_reader(std::fs::File::open(path)?)?;
            std::io::Result::Ok(hasher.finalize())
        })
        .await
        .map_err(|error| storage("hash a snapshot file", error))?
        .map_err(|error| storage("hash a snapshot file", error))?;
        Ok(if &hash == recorded.content_hash.0.as_blake3_hash() {
            PathState::InitialFile
        } else {
            PathState::Other
        })
    }
}

/// Copies the content of the declared file `declared` from the initial-file cache to the file
/// `name` of the directory of the read.
async fn load_declared(
    directory: &ScratchDirectory,
    loader: &FileLoader,
    environment_id: EnvironmentId,
    declared: &InitialAgentFile,
    name: &str,
) -> Result<Found, FileReadError> {
    let loaded = loader
        .get_source(environment_id, declared.content_hash, declared.size)
        .await
        .map_err(|error| storage("load an initial file", error))?;
    let path = directory.path().join(name);
    tokio::fs::copy(loaded.path().as_path(), &path)
        .await
        .map_err(|error| storage("copy an initial file", error))?;
    Ok(Found::File {
        path,
        saved_time: false,
    })
}

/// Restores what the tree holds at `relative`, where a path of `others` gives the file of the
/// first name of its group.
async fn restore_saved(
    directory: &ScratchDirectory,
    snapshot: &impl RestoreFile,
    relative: &Path,
    others: &[(&Path, &Path)],
) -> Result<Found, SnapshotReadFailure> {
    let saved = others
        .iter()
        .find(|(other, _)| *other == relative)
        .map_or(relative, |(_, first)| *first);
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
    let declared_read_only = |path: &Path| {
        record
            .initial_files
            .iter()
            .chain(record.provisioned_files.iter())
            .any(|file| {
                Path::new(&file.path.to_rel_string()) == path
                    && file.permissions == AgentFilePermissions::ReadOnly
            })
    };
    match record
        .left_out
        .iter()
        .find(|left_out| !declared_read_only(left_out))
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

/// What a read holds until its body ends or drops: its directory and its slot. A drop of the hold
/// removes the directory and gives the slot back.
struct ReadHold {
    _directory: ScratchDirectory,
    _slot: OwnedSemaphorePermit,
}

/// The body of a read of `length` bytes from `offset` of `file`. The body holds `hold` until it
/// ends or drops.
fn body(
    file: tokio::fs::File,
    offset: u64,
    length: u64,
    hold: ReadHold,
) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<Bytes, FileReadError>> + Send>> {
    futures::stream::unfold(Some((file, offset, length, hold)), |state| async move {
        let (mut file, offset, remaining, hold) = state?;
        if remaining == 0 {
            return None;
        }
        let chunk = remaining.min(FILE_READ_CHUNK_SIZE as u64) as usize;
        let read = async {
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let mut bytes = vec![0; chunk];
            file.read_exact(&mut bytes).await?;
            std::io::Result::Ok(bytes)
        }
        .await;
        match read {
            Ok(bytes) => Some((
                Ok(Bytes::from(bytes)),
                Some((file, offset + chunk as u64, remaining - chunk as u64, hold)),
            )),
            Err(error) => Some((
                Err(storage("read the file of a snapshot read", error)),
                None,
            )),
        }
    })
    .boxed()
}

/// The directory of one read, which a blocking task removes when the read drops it.
struct ScratchDirectory(Option<HostDirectory>);

impl ScratchDirectory {
    fn path(&self) -> &Path {
        self.0
            .as_ref()
            .map(|directory| directory.path().as_path())
            .unwrap_or(Path::new(""))
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        if let Some(directory) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || {
                if let Err(error) = directory.discard_blocking() {
                    tracing::warn!(%error, "Failed to remove the directory of a snapshot read");
                }
            });
        }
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
