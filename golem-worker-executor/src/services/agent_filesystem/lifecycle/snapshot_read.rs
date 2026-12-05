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
use super::initial_files::{DeclarationView, PathState, Step, plan, refuse_nested_seeds};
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
use std::collections::{BTreeSet, HashMap};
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
///
/// The install of a start decides the paths that the record or the start declares together, so
/// the read runs the plan of the install, [`plan`], on each declared path that is `relative`, above
/// it or below it. It reads what the saved tree holds at these paths and above them. The install
/// seeds a file under `relative`, which makes a directory there, or it removes a file above
/// `relative`. Where the plan finds a conflict at one of these paths, the start fails, and the read
/// gives what the tree holds at `relative`.
///
/// The read cannot list a saved directory. Where a new declaration is at a saved directory that
/// holds only the dropped initial files of the record, a start removes them and seeds the file,
/// but the read sees another object there and gives what the tree holds, until the agent starts
/// again.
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
    let old_files = related_declarations(
        record
            .initial_files
            .iter()
            .chain(record.provisioned_files.iter()),
        relative,
    );
    let new_files = related_declarations(
        snapshot
            .initial_files
            .iter()
            .chain(record.provisioned_files.iter()),
        relative,
    );
    let (old, new) = (view(&old_files), view(&new_files));
    let mut tree = SavedTree {
        directory,
        restore: snapshot.restore,
        record: &record,
        kinds: HashMap::new(),
    };
    tree.read(relative).await?;
    let recorded = old.get(relative).copied();
    if old == new {
        return tree.saved(relative, recorded, loader, environment_id).await;
    }
    // As `observe` does, the read looks only at the paths whose declarations change: the rule of
    // the plan keeps an equal declaration whatever the path holds.
    let paths = old
        .keys()
        .chain(new.keys())
        .copied()
        .filter(|path| old.get(path) != new.get(path))
        .collect::<BTreeSet<_>>();
    let mut states = HashMap::new();
    for path in paths {
        let state = tree.state(path, old.get(path).copied()).await?;
        states.insert(path, state);
    }
    let steps = match plan(&old, &new, |path| {
        states.get(path).copied().unwrap_or(PathState::Absent)
    }) {
        Ok(steps) if refuse_nested_seeds(&steps).is_ok() => steps,
        _ => return tree.saved(relative, recorded, loader, environment_id).await,
    };
    let seeded_here = steps.iter().find_map(|step| match step {
        Step::Seed { path, file, .. } if *path == relative => Some(*file),
        _ => None,
    });
    if let Some(file) = seeded_here {
        return Ok(load_declared(directory, loader, environment_id, file, "installed").await?);
    }
    if steps
        .iter()
        .any(|step| matches!(step, Step::Seed { path, .. } if related(path, relative)))
    {
        // A seed below the path makes a directory at it, and a seed above it makes a file there.
        return Ok(Found::Rejected(FileReadHead::NotRegular));
    }
    if steps
        .iter()
        .any(|step| matches!(step, Step::Unlink { path } if relative.starts_with(path)))
    {
        return Ok(Found::Rejected(FileReadHead::Absent));
    }
    tree.saved(relative, recorded, loader, environment_id).await
}

/// The declarations of `files` at `relative`, above it and below it, with their paths.
fn related_declarations<'a>(
    files: impl Iterator<Item = &'a InitialAgentFile>,
    relative: &Path,
) -> Vec<(PathBuf, &'a InitialAgentFile)> {
    files
        .map(|file| (PathBuf::from(file.path.to_rel_string()), file))
        .filter(|(path, _)| related(path, relative))
        .collect()
}

/// Whether `path` is `relative`, above it or below it.
fn related(path: &Path, relative: &Path) -> bool {
    path.starts_with(relative) || relative.starts_with(path)
}

/// The declarations of `files` by path.
fn view<'a>(files: &'a [(PathBuf, &'a InitialAgentFile)]) -> DeclarationView<'a> {
    files
        .iter()
        .map(|(path, file)| (path.as_path(), *file))
        .collect()
}

/// What the saved tree holds at a path, before the install of a start.
enum Kind {
    /// A read-only declared file that the tree leaves out. It is the initial file of its
    /// declaration in the record.
    LeftOut,
    /// A regular file, restored to this host path.
    File(PathBuf),
    Absent,
    Symlink,
    /// A directory, or an object of another kind.
    Other,
    /// A name above the path is a file that the record names: a left-out file or another name of
    /// a file with more than one name.
    UnderFile,
}

/// The paths of the saved tree that a read looked at.
struct SavedTree<'a, Restore> {
    directory: &'a ScratchDirectory,
    restore: &'a Restore,
    record: &'a CaptureRecord,
    kinds: HashMap<PathBuf, Kind>,
}

impl<Restore: RestoreFile> SavedTree<'_, Restore> {
    /// What the saved tree gives at `path`, which the read already read, where the record
    /// declares `recorded`. A left-out file comes from the initial-file cache.
    async fn saved(
        &self,
        path: &Path,
        recorded: Option<&InitialAgentFile>,
        loader: &FileLoader,
        environment_id: EnvironmentId,
    ) -> Result<Found, SnapshotReadFailure> {
        Ok(match (self.kinds.get(path), recorded) {
            (Some(Kind::LeftOut), Some(declared)) => {
                load_declared(self.directory, loader, environment_id, declared, "left-out").await?
            }
            (Some(Kind::LeftOut), None) => return Err(SnapshotReadFailure::Restore),
            (Some(Kind::File(file)), _) => Found::File {
                path: file.clone(),
                saved_time: true,
            },
            (Some(Kind::Absent), _) => Found::Rejected(FileReadHead::Absent),
            (Some(Kind::Symlink), _) => Found::Rejected(FileReadHead::Symlink),
            _ => Found::Rejected(FileReadHead::NotRegular),
        })
    }

    /// Reads what the tree holds at `path`, unless the read already did.
    async fn read(&mut self, path: &Path) -> Result<(), SnapshotReadFailure> {
        if self.kinds.contains_key(path) {
            return Ok(());
        }
        let kind = match self.record_kind(path) {
            Ok(kind) => kind,
            Err(saved) => {
                let into = self
                    .directory
                    .path()
                    .join(format!("file-{}", self.kinds.len()));
                tokio::fs::create_dir(&into)
                    .await
                    .map_err(|error| storage("make the directory of a snapshot file", error))?;
                match self
                    .restore
                    .restore_file(&Path::new(TREE_DIRECTORY).join(&saved), &into)
                    .await
                    .map_err(|error| {
                        restore_failure("restore a file of a filesystem snapshot", error)
                    })? {
                    SavedEntry::File => {
                        Kind::File(into.join(saved.file_name().unwrap_or_default()))
                    }
                    SavedEntry::Absent => Kind::Absent,
                    SavedEntry::Symlink => Kind::Symlink,
                    SavedEntry::NotRegular => Kind::Other,
                }
            }
        };
        self.kinds.insert(path.to_path_buf(), kind);
        Ok(())
    }

    /// What the record alone tells about `path`, or the path of the tree that holds the content
    /// of `path`: the first name of its link group, or the path itself.
    fn record_kind(&self, path: &Path) -> Result<Kind, PathBuf> {
        let record = self.record;
        let first_of = |path: &Path| {
            record.link_groups.iter().find_map(|group| {
                group
                    .others
                    .iter()
                    .any(|other| &**other == path)
                    .then(|| group.first.to_path_buf())
            })
        };
        let left_out = |path: &Path| record.left_out.iter().any(|left_out| &**left_out == path);
        if path
            .ancestors()
            .skip(1)
            .any(|ancestor| left_out(ancestor) || first_of(ancestor).is_some())
        {
            Ok(Kind::UnderFile)
        } else if left_out(path) {
            Ok(Kind::LeftOut)
        } else {
            Err(first_of(path).unwrap_or_else(|| path.to_path_buf()))
        }
    }

    /// What the install of a start finds at `path`, where the record declares `recorded`.
    async fn state(
        &mut self,
        path: &Path,
        recorded: Option<&InitialAgentFile>,
    ) -> Result<PathState, SnapshotReadFailure> {
        for ancestor in path.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            self.read(ancestor).await?;
            if matches!(
                self.kinds.get(ancestor),
                Some(Kind::File(_) | Kind::LeftOut | Kind::Symlink | Kind::UnderFile)
            ) {
                return Ok(PathState::Blocked);
            }
        }
        self.read(path).await?;
        Ok(match (self.kinds.get(path), recorded) {
            (Some(Kind::LeftOut), _) => PathState::InitialFile,
            (Some(Kind::Absent), _) => PathState::Absent,
            (Some(Kind::UnderFile), _) => PathState::Blocked,
            (Some(Kind::File(file)), Some(recorded)) => {
                if holds_initial_file(file, recorded).await? {
                    PathState::InitialFile
                } else {
                    PathState::Other
                }
            }
            _ => PathState::Other,
        })
    }
}

/// Whether the host file `path` is the initial file of `declared`, as
/// [`super::initial_files::initial_file_match`] decides: a regular file with the declared size
/// and content, without write permission where the declaration is read-only.
async fn holds_initial_file(
    path: &Path,
    declared: &InitialAgentFile,
) -> Result<bool, FileReadError> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| storage("read the metadata of a snapshot file", error))?;
    if metadata.len() != declared.size
        || (declared.permissions == AgentFilePermissions::ReadOnly
            && !metadata.permissions().readonly())
    {
        return Ok(false);
    }
    let path = path.to_path_buf();
    let hash = tokio::task::spawn_blocking(move || {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(std::fs::File::open(path)?)?;
        std::io::Result::Ok(hasher.finalize())
    })
    .await
    .map_err(|error| storage("hash a snapshot file", error))?
    .map_err(|error| storage("hash a snapshot file", error))?;
    Ok(&hash == declared.content_hash.0.as_blake3_hash())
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
