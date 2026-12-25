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

use self::path_resolution::resolve_host_path_target;
use self::sandbox_cleanup::{
    ExclusiveFilesystemLease, LeaseState, RestoringLeaseState, rollback_created_filesystem,
};
use self::tool_view::{Intent, Walked};
use self::tree_copy::{CapabilityTempFile, file_transfer};
use super::object_identity::{
    NativeFileIdentity, SandboxDirectoryId, SandboxObjectId, native_file_identity,
};
use super::open_handles::{
    AppendCoordinatorRegistry, NativeAppendCoordination, NativeDirectoryHandle, NativeFileHandle,
    SandboxDirectory, SandboxFile, SandboxFilePermissions, SandboxHandle,
};
use super::sandbox_paths::{SandboxPath, SandboxPathBase, SandboxResolvedPathTarget};
#[cfg(test)]
use super::scripted_adapter::scripted_handle_error;
use super::{
    DeleteError, InstalledLimits, LinkGroup, SandboxAccessMode, SandboxAttributes,
    SandboxDirectoryEntry, SandboxFileDisposition, SandboxFilesystemAdapter,
    SandboxFilesystemAllocationReader, SandboxFlushLevel, SandboxFollow, SandboxInspectionFailure,
    SandboxObjectKind, SandboxOpenOptions, SandboxReadRange, SandboxSymlinkTarget,
    SandboxTimeChange, SandboxTimeChanges, SandboxWriteAttempt, SandboxWritePlacement, SeedEntry,
};
use crate::filesystem::blocking::BlockingTask;
use crate::filesystem::errors::OperationContext;
use crate::filesystem::host_directories::HostPath;
use crate::filesystem::sandbox::FilesystemStorageError;
use crate::filesystem::volume::{AgentAccounting, FilesystemAllocation, FilesystemLimits};
use crate::filesystem::volume::{FilesystemVolume, NativeStorageProfile};
use bytes::Bytes;
use cap_fs_ext::{
    DirExt as _, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _,
    OpenOptionsMaybeDirExt, OpenOptionsSyncExt,
};
use fs_set_times::{SetTimes as _, SystemTimeSpec};
use std::fmt::Debug;
use std::fs::File;
use std::future::Future;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

mod allocation_observer;
pub(in crate::filesystem::sandbox) mod directory_provisioning;
pub(in crate::filesystem::sandbox) mod path_resolution;
pub(in crate::filesystem::sandbox) mod sandbox_cleanup;
pub(in crate::filesystem::sandbox) mod sandbox_provisioning;
mod tool_view;
pub(in crate::filesystem::sandbox) mod tree_copy;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(not(target_os = "linux"))]
#[path = "other.rs"]
mod platform;

pub(crate) use allocation_observer::SandboxFilesystemAllocationObserver;
pub(in crate::filesystem::sandbox) use path_resolution::{
    NativeNameModeProbe, NativeNameModeSource,
};
pub(in crate::filesystem::sandbox) use platform::QuotaAuthority;
pub(crate) use sandbox_provisioning::{SandboxFilesystemName, SandboxFilesystemProvisioning};
pub(in crate::filesystem::sandbox) use tool_view::{Place, PrivateDirectory, ViewDirectory};
pub(crate) use tool_view::{ToolView, ViewRefusal};
pub(crate) use tree_copy::TreeExclusions;

/// The directory of a sandbox that holds the files of the agent. The sandbox root itself is only
/// the container that is charged, limited and deleted as a whole.
const AGENT_DIRECTORY: &str = "agent";

pub(crate) struct SandboxFilesystem {
    pub(in crate::filesystem::sandbox) root: NativeRoot,
    pub(in crate::filesystem::sandbox) lease: ExclusiveFilesystemLease,
    pub(in crate::filesystem::sandbox) volume: FilesystemVolume,
    pub(in crate::filesystem::sandbox) quota_authority: QuotaAuthority,
    pub(in crate::filesystem::sandbox) name_mode_source: NativeNameModeSource,
    pub(in crate::filesystem::sandbox) name_mode_probe: NativeNameModeProbe,
    pub(in crate::filesystem::sandbox) append_coordinators: Arc<AppendCoordinatorRegistry>,
}

/// The root of the agent's files in a sandbox.
pub(in crate::filesystem::sandbox) struct NativeRoot {
    pub(in crate::filesystem::sandbox) path: Box<Path>,
    pub(in crate::filesystem::sandbox) directory: Arc<Mutex<Option<NativeRootHandles>>>,
}

/// One admission keeps the directory and, where the root has one, its unlinked regular
/// seed_flusher alive together.
#[derive(Clone)]
pub(in crate::filesystem::sandbox) struct NativeRootHandles {
    pub(in crate::filesystem::sandbox) directory: Arc<cap_std::fs::Dir>,
    /// The root of the sandbox, which holds the files of the agent and the private directories of
    /// its tools.
    pub(in crate::filesystem::sandbox) container: Arc<cap_std::fs::Dir>,
    pub(in crate::filesystem::sandbox) seed_flusher: Option<Arc<cap_std::fs::File>>,
}

impl NativeRootHandles {
    fn directory(&self) -> Arc<cap_std::fs::Dir> {
        Arc::clone(&self.directory)
    }
}

impl NativeRoot {
    /// The root at `path`, with its opened `directory`. The root keeps a seed_flusher when
    /// [`tree_copy::root_keeps_seed_flusher`] says so for `platform`.
    pub(in crate::filesystem::sandbox) fn new(
        path: PathBuf,
        directory: File,
        container: cap_std::fs::Dir,
        platform: tree_copy::SeedSyncPlatform,
    ) -> std::io::Result<Self> {
        let directory = Arc::new(cap_std::fs::Dir::from_std_file(directory));
        let seed_flusher = if tree_copy::root_keeps_seed_flusher(platform) {
            Some(Arc::new(tree_copy::finalize_operation(
                || CapabilityTempFile::new(&directory)?.into_unlinked(),
                || tree_copy::sync_ordinary_descriptor(directory.as_ref()),
            )?))
        } else {
            None
        };
        Ok(Self::from_handles(
            path,
            NativeRootHandles {
                directory,
                container: Arc::new(container),
                seed_flusher,
            },
        ))
    }

    async fn initialize(
        path: PathBuf,
        directory: File,
        container: cap_std::fs::Dir,
    ) -> Result<Self, FilesystemStorageError> {
        let error_path = path.clone().into_boxed_path();
        BlockingTask::Spawn
            .run(move || {
                Self::new(
                    path,
                    directory,
                    container,
                    tree_copy::native_seed_sync_platform(),
                )
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "initialize fresh runtime directory",
                    Some(&error_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "initialize fresh runtime directory",
                    Some(&error_path),
                    error,
                )
            })
    }

    fn from_handles(path: PathBuf, handles: NativeRootHandles) -> Self {
        Self {
            path: path.into_boxed_path(),
            directory: Arc::new(Mutex::new(Some(handles))),
        }
    }

    pub(in crate::filesystem::sandbox) fn close(&self) {
        self.directory
            .lock()
            .expect("sandbox filesystem root descriptor lock poisoned")
            .take();
    }
}

impl SandboxFilesystem {
    pub(in crate::filesystem::sandbox) fn new(
        root: NativeRoot,
        lease: LeaseState,
        volume: FilesystemVolume,
        quota_authority: QuotaAuthority,
        name_mode_source: NativeNameModeSource,
    ) -> Self {
        Self {
            root,
            lease: ExclusiveFilesystemLease {
                state: Mutex::new(Some(lease)),
            },
            volume,
            quota_authority,
            name_mode_source,
            name_mode_probe: NativeNameModeProbe::default(),
            append_coordinators: Arc::new(AppendCoordinatorRegistry::default()),
        }
    }

    pub(in crate::filesystem::sandbox) fn root(&self) -> &Path {
        &self.root.path
    }

    pub(in crate::filesystem::sandbox) async fn delete_owned_filesystem(
        self,
    ) -> Result<(), DeleteError<Self>> {
        self.root.close();
        let Some(mut state) = RestoringLeaseState::take(&self.lease.state) else {
            return Ok(());
        };
        match state.cleanup().delete().await {
            Ok(()) => {
                state.disarm();
                Ok(())
            }
            Err(source) => {
                drop(state);
                Err(DeleteError::new(self, source))
            }
        }
    }

    fn delete_and_verify_blocking(&self) -> Result<(), FilesystemStorageError> {
        self.root.close();
        let Some(mut state) = RestoringLeaseState::take(&self.lease.state) else {
            return Ok(());
        };
        state.cleanup().delete_blocking()?;
        state.disarm();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn root_for_test(&self) -> &Path {
        self.root()
    }
}

impl Drop for SandboxFilesystem {
    fn drop(&mut self) {
        if let Err(error) = self.delete_and_verify_blocking() {
            tracing::error!(error = %error, "Failed to delete sandbox filesystem during fallback cleanup");
        }
    }
}

#[cfg(all(test, unix))]
pub(in crate::filesystem::sandbox) mod root_user {
    pub(in crate::filesystem::sandbox) fn running_as_root() -> bool {
        // SAFETY: `geteuid` has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
}

/// What an open asks for, from its options.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::filesystem::sandbox) struct OpenRequest {
    /// The kind of object that the open expects.
    pub(in crate::filesystem::sandbox) expected: SandboxObjectKind,
    pub(in crate::filesystem::sandbox) access: SandboxAccessMode,
    pub(in crate::filesystem::sandbox) follow: SandboxFollow,
    /// The creation or truncation rule of a file open, and `None` when the open creates and
    /// truncates nothing.
    pub(in crate::filesystem::sandbox) disposition: Option<SandboxFileDisposition>,
    /// Whether the open is an inspection.
    pub(in crate::filesystem::sandbox) inspection: bool,
}

/// The flags of a native open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::filesystem::sandbox) struct NativeOpenFlags {
    pub(in crate::filesystem::sandbox) read: bool,
    pub(in crate::filesystem::sandbox) write: bool,
    pub(in crate::filesystem::sandbox) create: bool,
    pub(in crate::filesystem::sandbox) create_new: bool,
    pub(in crate::filesystem::sandbox) truncate: bool,
    pub(in crate::filesystem::sandbox) nonblock: bool,
    pub(in crate::filesystem::sandbox) follow: bool,
}

pub(in crate::filesystem::sandbox) enum HostHandle {
    File(Arc<cap_std::fs::File>),
    Directory(Arc<cap_std::fs::Dir>),
    View(ViewDirectory),
}

/// Tells whether `metadata` describes a regular file without write permission.
pub(in crate::filesystem::sandbox) fn is_read_only_file(metadata: &cap_std::fs::Metadata) -> bool {
    metadata.is_file() && metadata.permissions().readonly()
}

impl SandboxFilePermissions {
    pub(in crate::filesystem::sandbox) fn from_metadata(metadata: &cap_std::fs::Metadata) -> Self {
        if is_read_only_file(metadata) {
            Self::ReadOnly
        } else {
            Self::Writable
        }
    }
}

/// Gives what `options` ask for.
///
/// An inspection reads its object, does not follow a symlink, and creates nothing. An open of an
/// existing object creates nothing. A file open expects a regular file and has a disposition.
pub(in crate::filesystem::sandbox) fn open_request(options: SandboxOpenOptions) -> OpenRequest {
    match options {
        SandboxOpenOptions::Inspection { expected } => OpenRequest {
            expected,
            access: SandboxAccessMode::Read,
            follow: SandboxFollow::No,
            disposition: None,
            inspection: true,
        },
        SandboxOpenOptions::Existing {
            expected,
            access,
            follow,
        } => OpenRequest {
            expected,
            access,
            follow,
            disposition: None,
            inspection: false,
        },
        SandboxOpenOptions::File {
            access,
            disposition,
            follow,
        } => OpenRequest {
            expected: SandboxObjectKind::File,
            access,
            follow,
            disposition: Some(disposition),
            inspection: false,
        },
    }
}

/// Whether `path` is exactly one normal path component, as an inspection requires.
pub(in crate::filesystem::sandbox) fn is_single_normal_component(path: &Path) -> bool {
    let mut components = path.components();
    matches!(components.next(), Some(Component::Normal(name)) if name == path.as_os_str())
        && components.next().is_none()
}

/// Gives the native open flags of `options`.
///
/// A directory is opened for read only, whatever access the options ask for. A file is opened
/// for read with `Read` and `ReadAndSetTimes`, for write with `Write`, and for both with
/// `ReadWrite`. Each disposition writes: `CreateIfMissing` creates a missing file,
/// `CreateExclusive` creates a new file and fails on an existing one, `TruncateExisting` truncates
/// an existing file, and `CreateOrTruncate` does both of the first and the third. An inspection
/// does not block on a special file.
pub(in crate::filesystem::sandbox) fn native_open_flags(
    options: SandboxOpenOptions,
) -> NativeOpenFlags {
    let request = open_request(options);
    let (read, write) = if request.expected == SandboxObjectKind::Directory {
        (true, false)
    } else {
        match request.access {
            SandboxAccessMode::Read | SandboxAccessMode::ReadAndSetTimes => (true, false),
            SandboxAccessMode::Write => (false, true),
            SandboxAccessMode::ReadWrite => (true, true),
        }
    };
    let (create, create_new, truncate) = match request.disposition {
        None => (false, false, false),
        Some(SandboxFileDisposition::CreateIfMissing) => (true, false, false),
        Some(SandboxFileDisposition::CreateExclusive) => (false, true, false),
        Some(SandboxFileDisposition::TruncateExisting) => (false, false, true),
        Some(SandboxFileDisposition::CreateOrTruncate) => (true, false, true),
    };
    NativeOpenFlags {
        read,
        write: write || request.disposition.is_some(),
        create,
        create_new,
        truncate,
        nonblock: request.inspection,
        follow: request.follow == SandboxFollow::Yes,
    }
}

/// Checks that an opened object has the kind that the open expects. Another kind gives an
/// `InvalidInput` error that names both kinds.
pub(in crate::filesystem::sandbox) fn check_opened_kind(
    opened: SandboxObjectKind,
    expected: SandboxObjectKind,
) -> std::io::Result<()> {
    if opened == expected {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("expected {expected:?}, opened {opened:?}"),
        ))
    }
}

pub(in crate::filesystem::sandbox) fn check_inspection_kind(
    metadata: &cap_std::fs::Metadata,
    expected: SandboxObjectKind,
) -> std::io::Result<()> {
    let failure = if metadata.is_symlink() {
        Some(SandboxInspectionFailure::Symlink)
    } else if match expected {
        SandboxObjectKind::Directory => metadata.is_dir(),
        SandboxObjectKind::File => metadata.is_file(),
        SandboxObjectKind::Symlink => false,
    } {
        None
    } else {
        Some(SandboxInspectionFailure::NotRegular)
    };
    match failure {
        Some(failure) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            failure,
        )),
        None => Ok(()),
    }
}

impl SandboxFilesystemAdapter for SandboxFilesystem {
    type Provisioning = SandboxFilesystemProvisioning;
    type AllocationReader = SandboxFilesystemAllocationObserver;

    fn agent_accounting(&self) -> AgentAccounting {
        self.volume.agent_accounting()
    }

    async fn create_fresh(
        provisioning: Self::Provisioning,
        name: SandboxFilesystemName,
        limits: Option<FilesystemLimits>,
    ) -> Result<Self, FilesystemStorageError> {
        let filesystem = provisioning.create_fresh(name).await?;
        if let Some(limits) = limits
            && let Err(error) = SandboxFilesystem::install_storage_limits(&filesystem, limits).await
        {
            return Err(rollback_created_filesystem(filesystem, error).await);
        }
        Ok(filesystem)
    }

    fn tool_view(&self, tool: &str, sees_agent_files: bool) -> Arc<ToolView> {
        Arc::new(ToolView::new(
            self.root_directory_state(),
            tool,
            sees_agent_files,
            self.name_mode_source,
            self.name_mode_probe.clone(),
        ))
    }

    fn tool_view_root(
        &self,
        view: Arc<ToolView>,
    ) -> Result<SandboxDirectory, FilesystemStorageError> {
        view.root_directory()
            .and_then(|root| root.opened(self.root().to_path_buf()))
            .map_err(|error| {
                FilesystemStorageError::io("open the root of a tool view", Some(self.root()), error)
            })
    }

    async fn remove_private_directories(
        &self,
        view: Arc<ToolView>,
    ) -> Result<(), FilesystemStorageError> {
        let operation = "remove the private directories of a tool";
        BlockingTask::Spawn
            .run(move || view.remove_private_directories())
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(operation, None, error))
            })?
            .map_err(|error| FilesystemStorageError::cleanup_io(operation, None, error))
    }

    fn open(
        &self,
        target: SandboxPath,
        options: SandboxOpenOptions,
    ) -> impl Future<Output = Result<SandboxHandle, FilesystemStorageError>> + Send {
        let operation_path = target.operation_path(self.root());
        let opened_path = operation_path.clone();
        let append_coordinators = Arc::clone(&self.append_coordinators);
        let task = self.short_task();
        let root_directory = self.root_directory_state();
        async move {
            task.run(move || {
                let mut native_options = cap_std::fs::OpenOptions::new();
                native_options.maybe_dir(true);
                let request = open_request(options);
                if request.inspection {
                    if !is_single_normal_component(&target.path) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "inspection requires a single normal path component",
                        ));
                    }
                    // Reject FIFOs/devices before opening. Recheck the opened descriptor below.
                    check_inspection_kind(
                        &directory_for(&root_directory, &target)?.symlink_metadata(&target.path)?,
                        request.expected,
                    )?;
                }
                let flags = native_open_flags(options);
                if flags.nonblock {
                    native_options.nonblock(true);
                }
                native_options.read(flags.read).write(flags.write);
                // A directory takes the same right, because its times change the same way.
                native_io::set_times_right(&mut native_options, request.access);
                native_options
                    .create(flags.create)
                    .create_new(flags.create_new)
                    .truncate(flags.truncate);
                native_options.follow(if flags.follow {
                    FollowSymlinks::Yes
                } else {
                    FollowSymlinks::No
                });
                let (opened, parent) = match target.view() {
                    None => {
                        let directory = directory_for(&root_directory, &target)?;
                        (directory.open_with(&target.path, &native_options)?, None)
                    }
                    Some(base) => {
                        let opened = tool_view::open(
                            base,
                            &target.path,
                            target.confined,
                            request,
                            flags,
                            &mut native_options,
                        )?;
                        match opened {
                            tool_view::Opened::Directory(directory) => {
                                return Ok(SandboxHandle::Directory(
                                    directory.opened(opened_path)?,
                                ));
                            }
                            tool_view::Opened::Object { object, parent } => (object, Some(parent)),
                        }
                    }
                };
                let metadata = opened.metadata()?;
                if request.inspection {
                    check_inspection_kind(&metadata, request.expected)?;
                }
                let kind = object_kind(&metadata);
                check_opened_kind(kind, request.expected)?;
                let node = match kind {
                    SandboxObjectKind::Directory => {
                        let identity = native_file_identity(&metadata)?;
                        let directory =
                            Arc::new(cap_std::fs::Dir::from_std_file(opened.into_std()));
                        SandboxHandle::Directory(SandboxDirectory {
                            handle: match parent {
                                None => NativeDirectoryHandle::Host(directory),
                                Some(parent) => {
                                    NativeDirectoryHandle::View(parent.directory_below(directory))
                                }
                            },
                            path: opened_path.clone(),
                            directory_id: SandboxDirectoryId(identity),
                        })
                    }
                    SandboxObjectKind::File => {
                        let identity = native_file_identity(&metadata)?;
                        SandboxHandle::File(SandboxFile {
                            handle: NativeFileHandle::Host(Arc::new(opened)),
                            path: opened_path.clone(),
                            append_coordination: NativeAppendCoordination::new(
                                identity,
                                append_coordinators,
                            ),
                            permissions: SandboxFilePermissions::from_metadata(&metadata),
                            private: parent.and_then(|parent| parent.private()),
                        })
                    }
                    SandboxObjectKind::Symlink => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "opening a symlink without following it is not an open node",
                        ));
                    }
                };
                Ok(node)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "open sandbox filesystem path",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "open sandbox filesystem path",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn resolve_path_target(
        &self,
        target: SandboxPath,
    ) -> impl Future<Output = Result<SandboxResolvedPathTarget, FilesystemStorageError>> + Send
    {
        let operation_path = target.operation_path(self.root());
        let parent_path = operation_path
            .parent()
            .unwrap_or_else(|| self.root())
            .to_path_buf();
        let name_mode_source = self.name_mode_source;
        let name_mode_probe = self.name_mode_probe.clone();
        let task = self.short_task();
        let root_directory = self.root_directory_state();
        async move {
            task.run(move || {
                if let Some(base) = target.view() {
                    return tool_view::resolve(base, &target.path, target.confined, parent_path);
                }
                let base = directory_for(&root_directory, &target)?;
                resolve_host_path_target(
                    base,
                    target,
                    parent_path,
                    name_mode_source,
                    name_mode_probe,
                )
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "resolve sandbox filesystem namespace target",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "resolve sandbox filesystem namespace target",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn read(
        &self,
        file: &SandboxFile,
        range: SandboxReadRange,
    ) -> impl Future<Output = Result<Bytes, FilesystemStorageError>> + Send {
        let operation_path = file.path.clone();
        let file = file.host().cloned();
        let task = self.transfer_task(range.length);
        async move {
            let file = file?;
            task.run(move || {
                let mut buffer = vec![0; range.length];
                let mut read = 0;
                while read < buffer.len() {
                    let offset = range.offset.checked_add(read as u64).ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::InvalidInput, "read range overflow")
                    })?;
                    let count = native_io::read_at(&file, &mut buffer[read..], offset)?;
                    if count == 0 {
                        break;
                    }
                    read += count;
                }
                buffer.truncate(read);
                Ok(Bytes::from(buffer))
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "read sandbox filesystem file",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "read sandbox filesystem file",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn read_directory(
        &self,
        directory: &SandboxDirectory,
    ) -> impl Future<Output = Result<Vec<SandboxDirectoryEntry>, FilesystemStorageError>> + Send
    {
        let directory = directory.clone();
        let path = directory.path.clone();
        async move {
            BlockingTask::Spawn
                .run(move || {
                    if let Some(directory) = directory.view() {
                        return directory.list();
                    }
                    let directory = directory.host().map_err(std::io::Error::other)?;
                    let mut result = Vec::new();
                    for entry in directory.entries()? {
                        let entry = entry?;
                        let file_type = entry.file_type()?;
                        result.push(SandboxDirectoryEntry {
                            name: entry.file_name(),
                            kind: file_type_kind(&file_type),
                        });
                    }
                    Ok(result)
                })
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "read sandbox filesystem directory",
                        Some(&path),
                        error,
                    ))
                })?
                .map_err(|error| {
                    FilesystemStorageError::io(
                        "read sandbox filesystem directory",
                        Some(&path),
                        error,
                    )
                })
        }
    }

    fn read_link(
        &self,
        path: SandboxPath,
    ) -> impl Future<Output = Result<SandboxSymlinkTarget, FilesystemStorageError>> + Send {
        let operation_path = path.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let task = self.short_task();
        async move {
            task.run(move || {
                let at = locate(&root_directory, path, Intent::Read)?;
                // The link can point outside its directory, which the view permits.
                let in_view = matches!(at, Located::Tool(..));
                let (directory, path) = at.on_disk()?;
                if in_view {
                    directory.read_link_contents(path)
                } else {
                    directory.read_link(path)
                }
                .map(SandboxSymlinkTarget)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "read sandbox filesystem symlink",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "read sandbox filesystem symlink",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn write(
        &self,
        file: &SandboxFile,
        placement: SandboxWritePlacement,
        bytes: Bytes,
    ) -> impl Future<Output = Result<SandboxWriteAttempt, FilesystemStorageError>> + Send {
        let host = file.host().cloned();
        let path = file.path.clone();
        let task = self.transfer_task(bytes.len());
        async move {
            let file = match host {
                Ok(file) => file,
                Err(error) => return Ok(SandboxWriteAttempt::failed(0, error)),
            };
            let attempt = task
                .run(move || {
                    match placement {
                        SandboxWritePlacement::At(offset) => {
                            native_io::write_at(&file, &bytes, offset)
                        }
                        SandboxWritePlacement::Append => {
                            let mut file = file.as_ref().try_clone()?.into_std();
                            file.seek(SeekFrom::End(0))?;
                            file.write(&bytes)
                        }
                    }
                    .map(|written| written as u64)
                })
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "write sandbox filesystem file",
                        Some(&path),
                        error,
                    ))
                })?;
            Ok(match attempt {
                Ok(written) => SandboxWriteAttempt::completed(written),
                Err(error) => SandboxWriteAttempt::failed(
                    0,
                    FilesystemStorageError::io("write sandbox filesystem file", Some(&path), error),
                ),
            })
        }
    }

    fn get_handle_attributes(
        &self,
        node: SandboxHandle,
    ) -> impl Future<Output = Result<SandboxAttributes, FilesystemStorageError>> + Send {
        let path = handle_path(&node);
        let node = into_host_handle(node).map_err(|error| {
            FilesystemStorageError::io("read sandbox filesystem attributes", Some(&path), error)
        });
        let task = self.short_task();
        async move {
            let node = node?;
            task.run(move || node.attributes())
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "read sandbox filesystem attributes",
                        Some(&path),
                        error,
                    ))
                })?
                .map_err(|error| {
                    FilesystemStorageError::io(
                        "read sandbox filesystem attributes",
                        Some(&path),
                        error,
                    )
                })
        }
    }

    fn get_path_attributes(
        &self,
        target: SandboxPath,
        follow: SandboxFollow,
    ) -> impl Future<Output = Result<SandboxAttributes, FilesystemStorageError>> + Send {
        let path = target.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let task = self.short_task();
        async move {
            task.run(move || {
                if let Some(base) = target.view() {
                    return tool_view::path_attributes(base, &target.path, target.confined, follow);
                }
                let directory = directory_for(&root_directory, &target)?;
                path_metadata(&directory, &target.path, follow).and_then(attributes)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "read sandbox filesystem attributes",
                    Some(&path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io("read sandbox filesystem attributes", Some(&path), error)
            })
        }
    }

    fn is_same_open_object(
        &self,
        left: SandboxHandle,
        right: SandboxHandle,
    ) -> impl Future<Output = Result<bool, FilesystemStorageError>> + Send {
        let left = into_host_handle(left).map_err(|error| {
            FilesystemStorageError::io("compare sandbox filesystem objects", None, error)
        });
        let right = into_host_handle(right).map_err(|error| {
            FilesystemStorageError::io("compare sandbox filesystem objects", None, error)
        });
        let task = self.short_task();
        async move {
            let left = left?;
            let right = right?;
            task.run(move || Ok(left.identity()? == right.identity()?))
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "compare sandbox filesystem objects",
                        None,
                        error,
                    ))
                })?
                .map_err(|error| {
                    FilesystemStorageError::io("compare sandbox filesystem objects", None, error)
                })
        }
    }

    fn set_size(
        &self,
        file: &SandboxFile,
        size: u64,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let host = file.host().cloned();
        let path = file.path.clone();
        let task = self.short_task();
        async move {
            let file = host?;
            task.run(move || file.set_len(size))
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "resize sandbox filesystem file",
                        Some(&path),
                        error,
                    ))
                })?
                .map_err(|error| {
                    FilesystemStorageError::io("resize sandbox filesystem file", Some(&path), error)
                })
        }
    }

    fn set_handle_times(
        &self,
        node: SandboxHandle,
        times: SandboxTimeChanges,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let path = handle_path(&node);
        let node = into_host_handle(node).map_err(|error| {
            FilesystemStorageError::io("set sandbox filesystem times", Some(&path), error)
        });
        let task = self.short_task();
        async move {
            let node = node?;
            task.run(move || node.set_times(times))
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "set sandbox filesystem times",
                        Some(&path),
                        error,
                    ))
                })?
                .map_err(|error| {
                    FilesystemStorageError::io("set sandbox filesystem times", Some(&path), error)
                })
        }
    }

    fn set_path_times(
        &self,
        target: SandboxPath,
        follow: SandboxFollow,
        times: SandboxTimeChanges,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let path = target.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let task = self.short_task();
        async move {
            task.run(move || {
                if let Some(base) = target.view() {
                    return tool_view::set_path_times(
                        base,
                        &target.path,
                        target.confined,
                        follow,
                        times,
                    );
                }
                let directory = directory_for(&root_directory, &target)?;
                set_path_times(&directory, &target.path, follow, times)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "set sandbox filesystem times",
                    Some(&path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io("set sandbox filesystem times", Some(&path), error)
            })
        }
    }

    fn create_directory(
        &self,
        path: SandboxPath,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let operation_path = path.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let task = self.short_task();
        async move {
            task.run(move || {
                let (directory, path) = locate(&root_directory, path, Intent::Create)?.on_disk()?;
                directory.create_dir(path)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "create sandbox filesystem directory",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "create sandbox filesystem directory",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn create_symlink(
        &self,
        path: SandboxPath,
        target: SandboxSymlinkTarget,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let operation_path = path.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let task = self.short_task();
        async move {
            task.run(move || {
                let (directory, path) = locate(&root_directory, path, Intent::Create)?.on_disk()?;
                directory.symlink(target.0, path)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "create sandbox filesystem symlink",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "create sandbox filesystem symlink",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn hard_link(
        &self,
        source: SandboxPath,
        destination: SandboxPath,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let destination_path = destination.operation_path(self.root());
        let task = self.short_task();
        let root_directory = self.root_directory_state();
        async move {
            task.run(move || {
                let (source, destination) = locate_both(
                    locate(&root_directory, source, Intent::Read)?,
                    locate(&root_directory, destination, Intent::Create)?,
                )?;
                source.0.hard_link(source.1, &destination.0, destination.1)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "hard-link sandbox filesystem path",
                    Some(&destination_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "hard-link sandbox filesystem path",
                    Some(&destination_path),
                    error,
                )
            })
        }
    }

    fn rename(
        &self,
        source: SandboxPath,
        destination: SandboxPath,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let destination_path = destination.operation_path(self.root());
        let task = self.short_task();
        let root_directory = self.root_directory_state();
        async move {
            task.run(move || {
                let (source, destination) = locate_both(
                    locate(&root_directory, source, Intent::Remove)?,
                    locate(&root_directory, destination, Intent::Replace)?,
                )?;
                source.0.rename(source.1, &destination.0, destination.1)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "rename sandbox filesystem path",
                    Some(&destination_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "rename sandbox filesystem path",
                    Some(&destination_path),
                    error,
                )
            })
        }
    }

    fn remove_directory(
        &self,
        path: SandboxPath,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let operation_path = path.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let task = self.short_task();
        async move {
            task.run(move || {
                let (directory, path) = locate(&root_directory, path, Intent::Remove)?.on_disk()?;
                directory.remove_dir(path)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "remove sandbox filesystem directory",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "remove sandbox filesystem directory",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn unlink_file(
        &self,
        path: SandboxPath,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let operation_path = path.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let task = self.short_task();
        async move {
            task.run(move || {
                let (directory, path) = locate(&root_directory, path, Intent::Remove)?.on_disk()?;
                directory.remove_file_or_symlink(path)
            })
            .await
            .map_err(|error| {
                FilesystemStorageError::from(OperationContext::task_failure(
                    "unlink sandbox filesystem file",
                    Some(&operation_path),
                    error,
                ))
            })?
            .map_err(|error| {
                FilesystemStorageError::io(
                    "unlink sandbox filesystem file",
                    Some(&operation_path),
                    error,
                )
            })
        }
    }

    fn flush(
        &self,
        node: &SandboxHandle,
        level: SandboxFlushLevel,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let path = match node {
            SandboxHandle::File(file) => file.path.clone(),
            SandboxHandle::Directory(directory) => directory.path.clone(),
        };
        let node = node.clone();
        async move {
            BlockingTask::Spawn
                .run(move || host_handle(&node)?.flush(level))
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "flush sandbox filesystem node",
                        Some(&path),
                        error,
                    ))
                })?
                .map_err(|error| {
                    FilesystemStorageError::io("flush sandbox filesystem node", Some(&path), error)
                })
        }
    }

    async fn close(&self, node: SandboxHandle) -> Result<(), FilesystemStorageError> {
        drop(node);
        Ok(())
    }

    fn seed(
        &self,
        entries: Box<[SeedEntry]>,
    ) -> impl Future<Output = Result<(), FilesystemStorageError>> + Send {
        let materialization_root: Arc<Path> = Arc::from(self.root());
        let root_directory = self.root_directory_state();
        let platform = tree_copy::native_seed_sync_platform();
        let policy = tree_copy::SeedSyncPolicy::new(
            platform,
            file_transfer(platform, self.volume.file_copy_mode(), self.quota_authority),
        );
        async move {
            let error_path = Arc::clone(&materialization_root);
            BlockingTask::Spawn
                .run(move || {
                    let admitted = if policy.requires_batch_root() {
                        Some(admit_root(&root_directory).map_err(|error| {
                            FilesystemStorageError::io(
                                "admit sandbox filesystem seed",
                                Some(&materialization_root),
                                error,
                            )
                        })?)
                    } else {
                        None
                    };
                    tree_copy::finalize_operation(
                        || {
                            entries.iter().try_for_each(|entry| {
                                let context = tree_copy::SeedContext {
                                    policy,
                                    access: entry.access,
                                    placement: entry.placement,
                                };
                                match &admitted {
                                    Some(root) => {
                                        base_directory(&entry.target, || Ok(root.directory()))
                                    }
                                    None => directory_for(&root_directory, &entry.target),
                                }
                                .and_then(|base| {
                                    tree_copy::seed_entry(
                                        context,
                                        &base,
                                        entry.source.as_path(),
                                        &entry.target.path,
                                    )
                                })
                                .map_err(|error| {
                                    FilesystemStorageError::io(
                                        "seed sandbox filesystem entry",
                                        Some(&entry.target.operation_path(&materialization_root)),
                                        error,
                                    )
                                })
                            })
                        },
                        || {
                            tree_copy::sync_seed_batch(
                                policy,
                                admitted.as_ref(),
                                &materialization_root,
                            )
                            .map_err(|error| {
                                FilesystemStorageError::io(
                                    "sync seeded sandbox filesystem",
                                    Some(&materialization_root),
                                    error,
                                )
                            })
                        },
                    )
                })
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "seed sandbox filesystem",
                        Some(&error_path),
                        error,
                    ))
                })?
        }
    }

    async fn observe_allocation(&self) -> Result<FilesystemAllocation, FilesystemStorageError> {
        SandboxFilesystem::observe_project_allocation(self)
            .await?
            .ok_or_else(|| FilesystemStorageError::allocation_unsupported(Some(self.root())))
    }

    fn allocation_reader(&self) -> Self::AllocationReader {
        SandboxFilesystemAllocationObserver::new(self)
    }

    fn install_limits(
        &self,
        limits: FilesystemLimits,
    ) -> impl Future<Output = Result<InstalledLimits, FilesystemStorageError>> + Send {
        SandboxFilesystem::install_storage_limits(self, limits)
    }

    fn copy_contents(
        &self,
        source: SandboxPath,
        excluded: Arc<TreeExclusions>,
        target: &HostPath,
    ) -> impl Future<Output = Result<Box<[LinkGroup]>, FilesystemStorageError>> + Send {
        let transfer = file_transfer(
            tree_copy::native_seed_sync_platform(),
            self.volume.file_copy_mode(),
            QuotaAuthority::Unsupported,
        );
        let operation_path = source.operation_path(self.root());
        let root_directory = self.root_directory_state();
        let target = target.clone();
        async move {
            BlockingTask::Spawn
                .run(move || {
                    let base = directory_for(&root_directory, &source)?;
                    tree_copy::copy_contents(
                        &base,
                        &source.path,
                        &excluded,
                        target.as_path(),
                        transfer,
                    )
                })
                .await
                .map_err(|error| {
                    FilesystemStorageError::from(OperationContext::task_failure(
                        "copy sandbox filesystem contents",
                        Some(&operation_path),
                        error,
                    ))
                })?
                .map_err(|error| {
                    FilesystemStorageError::io(
                        "copy sandbox filesystem contents",
                        Some(&operation_path),
                        error,
                    )
                })
        }
    }

    async fn delete_and_verify(self) -> Result<(), DeleteError<Self>> {
        SandboxFilesystem::delete_owned_filesystem(self).await
    }
}

impl SandboxFilesystemAllocationReader for SandboxFilesystemAllocationObserver {
    fn read_allocation(
        &self,
    ) -> impl Future<Output = Result<FilesystemAllocation, FilesystemStorageError>> + Send {
        self.observe()
    }
}

impl SandboxFilesystem {
    // Only bounded work on known-local storage may block in place. Enumeration, copying,
    // flushing and quota operations always use the blocking pool.
    fn short_task(&self) -> BlockingTask {
        match self.volume.storage_profile() {
            NativeStorageProfile::KnownLocal => BlockingTask::InPlace,
            NativeStorageProfile::Unknown => BlockingTask::Spawn,
        }
    }

    fn transfer_task(&self, bytes: usize) -> BlockingTask {
        const MAX_SHORT_TRANSFER_BYTES: usize = 64 * 1024;
        if bytes <= MAX_SHORT_TRANSFER_BYTES {
            self.short_task()
        } else {
            BlockingTask::Spawn
        }
    }

    pub(in crate::filesystem::sandbox) fn root_directory_state(
        &self,
    ) -> Arc<Mutex<Option<NativeRootHandles>>> {
        Arc::clone(&self.root.directory)
    }
}

pub(in crate::filesystem::sandbox) fn handle_path(node: &SandboxHandle) -> PathBuf {
    match node {
        SandboxHandle::File(file) => file.path.clone(),
        SandboxHandle::Directory(directory) => directory.path.clone(),
    }
}

pub(in crate::filesystem::sandbox) fn admit_root(
    root: &Arc<Mutex<Option<NativeRootHandles>>>,
) -> std::io::Result<NativeRootHandles> {
    root.lock()
        .expect("sandbox filesystem root descriptor lock poisoned")
        .as_ref()
        .cloned()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "sandbox filesystem root has been released",
            )
        })
}

/// Gives the directory that `target` is relative to. `root` gives the root directory of the
/// sandbox, and is called only for a target at the root.
pub(in crate::filesystem::sandbox) fn base_directory(
    target: &SandboxPath,
    root: impl FnOnce() -> std::io::Result<Arc<cap_std::fs::Dir>>,
) -> std::io::Result<Arc<cap_std::fs::Dir>> {
    match &target.base {
        SandboxPathBase::Directory(directory) => {
            directory.host().cloned().map_err(std::io::Error::other)
        }
        SandboxPathBase::Root => root(),
    }
}

pub(in crate::filesystem::sandbox) fn directory_for(
    root: &Arc<Mutex<Option<NativeRootHandles>>>,
    target: &SandboxPath,
) -> std::io::Result<Arc<cap_std::fs::Dir>> {
    base_directory(target, || {
        let directory = admit_root(root)?.directory();
        #[cfg(test)]
        if benchmark_disable_root_capability_reuse() {
            return directory.try_clone().map(Arc::new);
        }
        Ok(directory)
    })
}

/// A directory, and the path in it on which an operation runs.
type OnDisk = (Arc<cap_std::fs::Dir>, PathBuf);

/// Where an operation on the entry at a path runs.
enum Located {
    /// A path of the agent, from a directory.
    Agent(Arc<cap_std::fs::Dir>, PathBuf),
    /// A path that the operation uses with an intent in the view of a tool.
    Tool(Walked, Intent),
}

impl Located {
    /// The directory and the path in it for the operation. Call this after every check that can
    /// refuse the operation (see [`Walked::on_disk`]).
    fn on_disk(self) -> std::io::Result<OnDisk> {
        match self {
            Self::Agent(directory, path) => Ok((directory, path)),
            Self::Tool(walked, intent) => walked.on_disk(intent),
        }
    }

    /// The private directory of the tool that holds the entry.
    fn private(&self) -> Option<PrivateDirectory> {
        match self {
            Self::Agent(..) => None,
            Self::Tool(walked, _) => walked.private(),
        }
    }
}

fn locate(
    root: &Arc<Mutex<Option<NativeRootHandles>>>,
    target: SandboxPath,
    intent: Intent,
) -> std::io::Result<Located> {
    let Some(base) = target.view() else {
        return Ok(Located::Agent(directory_for(root, &target)?, target.path));
    };
    let walked = tool_view::walk(
        base,
        &target.path,
        SandboxFollow::No,
        intent,
        target.confined,
    )?;
    if intent == Intent::Create && walked.is_directory_of_view() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    Ok(Located::Tool(walked, intent))
}

/// The places for an operation that gives the object at `source` the name `destination`.
///
/// A private directory of a tool is a mount for the tool, so an object cannot get a name on the
/// other side of its boundary. A hard link would also make a file that a tool can only read a
/// file in its scratch directory, which it can write.
fn locate_both(source: Located, destination: Located) -> std::io::Result<(OnDisk, OnDisk)> {
    if source.private() != destination.private() {
        return Err(std::io::ErrorKind::CrossesDevices.into());
    }
    let source = source.on_disk()?;
    if matches!(destination, Located::Tool(..)) {
        source.0.symlink_metadata(&source.1)?;
    }
    Ok((source, destination.on_disk()?))
}

#[cfg(test)]
pub(in crate::filesystem::sandbox) fn benchmark_disable_root_capability_reuse() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| {
        std::env::var("GOLEM_FILESYSTEM_BENCHMARK_DISABLE_ROOT_CAPABILITY_REUSE").as_deref()
            == Ok("1")
    })
}

pub(in crate::filesystem::sandbox) fn path_metadata(
    directory: &cap_std::fs::Dir,
    path: &Path,
    follow: SandboxFollow,
) -> std::io::Result<cap_std::fs::Metadata> {
    if path.as_os_str().is_empty() {
        return directory.dir_metadata();
    }
    match follow {
        SandboxFollow::Yes => directory.metadata(path),
        SandboxFollow::No => directory.symlink_metadata(path),
    }
}

pub(in crate::filesystem::sandbox) fn set_path_times(
    directory: &cap_std::fs::Dir,
    path: &Path,
    follow: SandboxFollow,
    times: SandboxTimeChanges,
) -> std::io::Result<()> {
    let now = SystemTime::now();
    let accessed = time_spec(times.accessed, now);
    let modified = time_spec(times.modified, now);
    match follow {
        SandboxFollow::Yes => cap_fs_ext::DirExt::set_times(
            directory,
            path,
            accessed.map(cap_time_spec),
            modified.map(cap_time_spec),
        ),
        SandboxFollow::No => directory.set_symlink_times(
            path,
            accessed.map(cap_time_spec),
            modified.map(cap_time_spec),
        ),
    }
}

impl HostHandle {
    fn attributes(&self) -> std::io::Result<SandboxAttributes> {
        match self {
            Self::File(file) => file.metadata().and_then(attributes),
            Self::Directory(directory) => directory.dir_metadata().and_then(attributes),
            Self::View(directory) => directory.attributes(),
        }
    }

    fn identity(&self) -> std::io::Result<NativeFileIdentity> {
        match self {
            Self::File(file) => native_file_identity(&file.metadata()?),
            Self::Directory(directory) => native_file_identity(&directory.dir_metadata()?),
            Self::View(directory) => Ok(directory.identity()?.0),
        }
    }

    pub(in crate::filesystem::sandbox) fn set_times(
        &self,
        times: SandboxTimeChanges,
    ) -> std::io::Result<()> {
        let now = SystemTime::now();
        let accessed = time_spec(times.accessed, now);
        let modified = time_spec(times.modified, now);
        match self {
            Self::File(file) => file.set_times(accessed, modified),
            Self::Directory(directory) => directory.set_times(accessed, modified),
            Self::View(directory) => match directory.on_disk()? {
                Some(directory) => {
                    fs_set_times::SetTimes::set_times(&directory, accessed, modified)
                }
                None => Ok(()),
            },
        }
    }

    pub(in crate::filesystem::sandbox) fn flush(
        &self,
        level: SandboxFlushLevel,
    ) -> std::io::Result<()> {
        let file = match self {
            Self::File(file) => file.as_ref().try_clone()?.into_std(),
            Self::Directory(directory) => return native_io::flush_directory(directory, level),
            Self::View(directory) => {
                return match directory.on_disk()? {
                    Some(directory) => native_io::flush_directory(&directory, level),
                    None => Ok(()),
                };
            }
        };
        let result = match level {
            SandboxFlushLevel::Data => file.sync_data(),
            SandboxFlushLevel::DataAndMetadata => file.sync_all(),
        };
        native_io::flush_result(self, result)
    }
}

#[cfg(unix)]
mod native_io {
    use super::{HostHandle, SandboxAccessMode, SandboxFlushLevel};
    use cap_std::fs::{File, FileExt as _, OpenOptions};

    pub(super) fn set_times_right(_options: &mut OpenOptions, _access: SandboxAccessMode) {}

    pub(super) fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> std::io::Result<usize> {
        file.read_at(bytes, offset)
    }

    pub(super) fn write_at(file: &File, bytes: &[u8], offset: u64) -> std::io::Result<usize> {
        file.write_at(bytes, offset)
    }

    pub(super) fn flush_directory(
        directory: &cap_std::fs::Dir,
        level: SandboxFlushLevel,
    ) -> std::io::Result<()> {
        let directory = directory.try_clone()?.into_std_file();
        match level {
            SandboxFlushLevel::Data => directory.sync_data(),
            SandboxFlushLevel::DataAndMetadata => directory.sync_all(),
        }
    }

    pub(super) fn flush_result(
        _handle: &HostHandle,
        result: std::io::Result<()>,
    ) -> std::io::Result<()> {
        result
    }
}

#[cfg(windows)]
mod native_io {
    use super::{HostHandle, SandboxAccessMode, SandboxFlushLevel};
    use cap_std::fs::{File, FileExt as _, OpenOptions, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, FILE_WRITE_ATTRIBUTES};

    /// A read open does not carry FILE_WRITE_ATTRIBUTES. An explicit access mode must retain
    /// the read rights together with the right that SetFileTime needs.
    pub(super) fn set_times_right(options: &mut OpenOptions, access: SandboxAccessMode) {
        if access == SandboxAccessMode::ReadAndSetTimes {
            options.access_mode(FILE_GENERIC_READ | FILE_WRITE_ATTRIBUTES);
        }
    }

    pub(super) fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> std::io::Result<usize> {
        file.seek_read(bytes, offset)
    }

    pub(super) fn write_at(file: &File, bytes: &[u8], offset: u64) -> std::io::Result<usize> {
        file.seek_write(bytes, offset)
    }

    pub(super) fn flush_directory(
        _directory: &cap_std::fs::Dir,
        _level: SandboxFlushLevel,
    ) -> std::io::Result<()> {
        // Windows does not support FlushFileBuffers on directories.
        Ok(())
    }

    pub(super) fn flush_result(
        handle: &HostHandle,
        result: std::io::Result<()>,
    ) -> std::io::Result<()> {
        if matches!(handle, HostHandle::File(_))
            && result.as_ref().is_err_and(|error| {
                error.raw_os_error()
                    == Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as _)
            })
        {
            return Ok(());
        }
        result
    }
}

pub(in crate::filesystem::sandbox) fn host_handle(
    node: &SandboxHandle,
) -> std::io::Result<HostHandle> {
    match node {
        SandboxHandle::File(file) => Ok(HostHandle::File(
            file.host().cloned().map_err(std::io::Error::other)?,
        )),
        SandboxHandle::Directory(directory) => match directory.view() {
            Some(directory) => Ok(HostHandle::View(directory.clone())),
            None => Ok(HostHandle::Directory(
                directory.host().cloned().map_err(std::io::Error::other)?,
            )),
        },
    }
}

pub(in crate::filesystem::sandbox) fn into_host_handle(
    node: SandboxHandle,
) -> std::io::Result<HostHandle> {
    match node {
        SandboxHandle::File(file) => match file.handle {
            NativeFileHandle::Host(file) => Ok(HostHandle::File(file)),
            #[cfg(test)]
            NativeFileHandle::Scripted(_) => Err(std::io::Error::other(scripted_handle_error(
                "use scripted file",
            ))),
        },
        SandboxHandle::Directory(directory) => match directory.handle {
            NativeDirectoryHandle::Host(directory) => Ok(HostHandle::Directory(directory)),
            NativeDirectoryHandle::View(directory) => Ok(HostHandle::View(directory)),
            #[cfg(test)]
            NativeDirectoryHandle::Scripted(_) => Err(std::io::Error::other(
                scripted_handle_error("use scripted directory"),
            )),
        },
    }
}

pub(in crate::filesystem::sandbox) fn object_kind(
    metadata: &cap_std::fs::Metadata,
) -> SandboxObjectKind {
    let file_type = metadata.file_type();
    file_type_kind(&file_type)
}

pub(in crate::filesystem::sandbox) fn file_type_kind(
    file_type: &cap_std::fs::FileType,
) -> SandboxObjectKind {
    if file_type.is_dir() {
        SandboxObjectKind::Directory
    } else if file_type.is_symlink() {
        SandboxObjectKind::Symlink
    } else {
        SandboxObjectKind::File
    }
}

pub(in crate::filesystem::sandbox) fn attributes(
    metadata: cap_std::fs::Metadata,
) -> std::io::Result<SandboxAttributes> {
    Ok(SandboxAttributes {
        kind: object_kind(&metadata),
        link_count: metadata.nlink(),
        size: metadata.len(),
        accessed: metadata.accessed().ok().map(|time| time.into_std()),
        modified: metadata.modified().ok().map(|time| time.into_std()),
        read_only: metadata.permissions().readonly(),
        object: SandboxObjectId(native_file_identity(&metadata)?),
    })
}

pub(in crate::filesystem::sandbox) fn time_spec(
    change: SandboxTimeChange,
    now: SystemTime,
) -> Option<SystemTimeSpec> {
    match change {
        SandboxTimeChange::Keep => None,
        SandboxTimeChange::Now => Some(SystemTimeSpec::Absolute(now)),
        SandboxTimeChange::Set(time) => Some(SystemTimeSpec::Absolute(time)),
    }
}

pub(in crate::filesystem::sandbox) fn cap_time_spec(
    spec: SystemTimeSpec,
) -> cap_fs_ext::SystemTimeSpec {
    match spec {
        SystemTimeSpec::Absolute(time) => {
            cap_fs_ext::SystemTimeSpec::Absolute(cap_std::time::SystemTime::from_std(time))
        }
        SystemTimeSpec::SymbolicNow => cap_fs_ext::SystemTimeSpec::SymbolicNow,
    }
}

#[cfg(test)]
mod tests;
