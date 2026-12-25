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

//! The path operations of a tool that differ from those of the agent.

use super::super::path_resolution::{native_name_comparison_mode, resolved_entry};
use super::super::{
    NativeOpenFlags, OpenRequest, attributes, check_opened_kind, file_type_kind, is_read_only_file,
    native_io,
};
use super::{FinalEntry, Intent, MAX_LOOKUPS_OF_ONE_NAME, Place, ViewDirectory, refreshed, walk};
use crate::filesystem::sandbox::name_comparison::{
    NativeNameComparisonMode, NativeNameCoordinationKey, SandboxNameComparisonKey,
};
use crate::filesystem::sandbox::object_identity::{SandboxObjectId, directory_identity};
use crate::filesystem::sandbox::open_handles::{NativeDirectoryHandle, SandboxDirectory};
use crate::filesystem::sandbox::sandbox_paths::{ResolvedPathEntry, SandboxResolvedPathTarget};
use crate::filesystem::sandbox::{
    SandboxAccessMode, SandboxAttributes, SandboxDirectoryEntry, SandboxFollow, SandboxObjectKind,
    SandboxTimeChanges,
};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _, OpenOptionsMaybeDirExt as _};
use std::io::{ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What an open in a view gives.
pub(in crate::filesystem::sandbox::host_adapter) enum Opened {
    /// A directory that the view puts at the path.
    Directory(ViewDirectory),
    /// An object on disk, and the directory that holds it.
    Object {
        object: cap_std::fs::File,
        parent: ViewDirectory,
    },
}

impl ViewDirectory {
    /// The handle of the directory for the tool that opened it at `path`.
    pub(in crate::filesystem::sandbox::host_adapter) fn opened(
        self,
        path: PathBuf,
    ) -> Result<SandboxDirectory> {
        Ok(SandboxDirectory {
            directory_id: self.identity()?,
            handle: NativeDirectoryHandle::View(self),
            path,
        })
    }

    /// `directory`, which is an entry on disk of this directory.
    pub(in crate::filesystem::sandbox::host_adapter) fn directory_below(
        &self,
        directory: Arc<cap_std::fs::Dir>,
    ) -> Self {
        self.beside(self.place.below(), Some(directory))
    }

    /// The directory on disk, if there is one now, open for an operation on the directory itself.
    /// The directories that the walk opens serve only as the start of a path.
    pub(in crate::filesystem::sandbox::host_adapter) fn on_disk(
        &self,
    ) -> Result<Option<cap_std::fs::Dir>> {
        let Some(directory) = refreshed(self, Intent::Inspect)?.directory else {
            return Ok(None);
        };
        reopened(&directory).map(Some)
    }

    pub(in crate::filesystem::sandbox::host_adapter) fn attributes(
        &self,
    ) -> Result<SandboxAttributes> {
        let object = SandboxObjectId(self.identity()?.0);
        Ok(match refreshed(self, Intent::Inspect)?.directory {
            Some(directory) => SandboxAttributes {
                object,
                ..attributes(directory.dir_metadata()?)?
            },
            None => SandboxAttributes {
                kind: SandboxObjectKind::Directory,
                link_count: 1,
                size: 0,
                accessed: None,
                modified: None,
                read_only: false,
                object,
            },
        })
    }

    pub(in crate::filesystem::sandbox::host_adapter) fn list(
        &self,
    ) -> Result<Vec<SandboxDirectoryEntry>> {
        Ok(refreshed(self, Intent::Read)?
            .entries()?
            .into_iter()
            .map(|(name, file_type)| SandboxDirectoryEntry {
                name,
                kind: file_type.map_or(SandboxObjectKind::Directory, |file_type| {
                    file_type_kind(&file_type)
                }),
            })
            .collect())
    }
}

/// `directory`, open for an operation on the directory itself.
pub(super) fn reopened(directory: &cap_std::fs::Dir) -> Result<cap_std::fs::Dir> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).maybe_dir(true);
    native_io::set_times_right(&mut options, SandboxAccessMode::ReadAndSetTimes);
    let directory = directory.open_with(".", &options)?;
    Ok(cap_std::fs::Dir::from_std_file(directory.into_std()))
}

/// Opens the object at `path`. The caller sets every option except the one that follows symlinks.
pub(in crate::filesystem::sandbox::host_adapter) fn open(
    base: &ViewDirectory,
    path: &Path,
    confined: bool,
    request: OpenRequest,
    flags: NativeOpenFlags,
    options: &mut cap_std::fs::OpenOptions,
) -> Result<Opened> {
    let intent = if flags.create || flags.create_new {
        Intent::Create
    } else if flags.write {
        Intent::Modify
    } else {
        Intent::Read
    };
    let follow = if flags.follow && !flags.create_new {
        SandboxFollow::Yes
    } else {
        SandboxFollow::No
    };
    options.follow(FollowSymlinks::No);
    let mut walks = 0;
    loop {
        let walked = walk(base, path, follow, intent, confined)?;
        if let FinalEntry::Directory(directory) = walked.entry {
            if flags.create_new {
                return Err(ErrorKind::AlreadyExists.into());
            }
            if flags.write {
                return Err(ErrorKind::IsADirectory.into());
            }
            check_opened_kind(SandboxObjectKind::Directory, request.expected)?;
            return Ok(Opened::Directory(directory));
        }
        let (directory, name) = walked.on_disk(intent)?;
        walks += 1;
        match directory.open_with(&name, options) {
            Ok(object) => {
                return Ok(Opened::Object {
                    object,
                    parent: walked.parent,
                });
            }
            // Another invocation can put a symlink at the name after the walk.
            Err(_)
                if follow == SandboxFollow::Yes
                    && walks < MAX_LOOKUPS_OF_ONE_NAME
                    && directory
                        .symlink_metadata(&name)
                        .is_ok_and(|metadata| metadata.is_symlink()) => {}
            Err(error) => return Err(error),
        }
    }
}

pub(in crate::filesystem::sandbox::host_adapter) fn path_attributes(
    base: &ViewDirectory,
    path: &Path,
    confined: bool,
    follow: SandboxFollow,
) -> Result<SandboxAttributes> {
    let walked = walk(base, path, follow, Intent::Inspect, confined)?;
    if let FinalEntry::Directory(directory) = &walked.entry {
        return directory.attributes();
    }
    let (directory, name) = walked.on_disk(Intent::Inspect)?;
    directory.symlink_metadata(name).and_then(attributes)
}

/// Sets the times of the object at `path`. A directory that is not on disk keeps no times. The
/// caller refuses the change of an object that the tool can only read: a replay also puts back
/// the times of such an object.
pub(in crate::filesystem::sandbox::host_adapter) fn set_path_times(
    base: &ViewDirectory,
    path: &Path,
    confined: bool,
    follow: SandboxFollow,
    times: SandboxTimeChanges,
) -> Result<()> {
    let walked = walk(base, path, follow, Intent::Inspect, confined)?;
    if let FinalEntry::Directory(directory) = &walked.entry
        && directory.directory.is_none()
    {
        return Ok(());
    }
    let (directory, name) = walked.on_disk(Intent::Inspect)?;
    super::super::set_path_times(&directory, &name, SandboxFollow::No, times)
}

/// Resolves `path` to its parent and the entry in it. This creates nothing on disk, so the parent
/// can be a directory that is not there yet.
pub(in crate::filesystem::sandbox::host_adapter) fn resolve(
    base: &ViewDirectory,
    path: &Path,
    confined: bool,
    parent_path: PathBuf,
) -> Result<SandboxResolvedPathTarget> {
    // A namespace operation names the entry itself, also a symlink with a separator behind it.
    let path = &path.components().collect::<PathBuf>();
    let walked = walk(base, path, SandboxFollow::No, Intent::Inspect, confined)?;
    let parent = &walked.parent;
    // A directory that is not on disk gets created on the filesystem of the agent root.
    let directory = match &parent.directory {
        Some(directory) => Arc::clone(directory),
        None => parent.view.agent_root()?,
    };
    let mode = native_name_comparison_mode(
        &directory,
        &directory_identity(&directory)?,
        parent.view.name_mode_source,
        &parent.view.name_mode_probe,
    )?;
    let entry = match (&walked.entry, &parent.directory) {
        (FinalEntry::Directory(directory), _) => {
            ResolvedPathEntry::Directory(directory.identity()?)
        }
        (FinalEntry::Name, None) => ResolvedPathEntry::Missing,
        (FinalEntry::Name, Some(directory)) => resolved_entry(directory, &walked.name, || {
            let referent = walk(base, path, SandboxFollow::Yes, Intent::Inspect, confined)?;
            if referent.is_directory_of_view() {
                return Ok(false);
            }
            let (directory, name) = referent.on_disk(Intent::Inspect)?;
            Ok(is_read_only_file(&directory.symlink_metadata(name)?))
        })?,
    };
    // An entry in a parent that the agent does not have conflicts with the creation of the parent.
    // The agent can only change such an entry after that.
    let (key_parent, key_name) = match (parent.place, &parent.directory) {
        (Place::Parent(private), None) if parent.view.sees_agent_files => (
            directory_identity(&directory)?,
            private.parent_name().into(),
        ),
        _ => (parent.identity()?, walked.name.clone()),
    };
    let parent = walked.parent.opened(parent_path)?;
    Ok(SandboxResolvedPathTarget {
        name_comparison_key: SandboxNameComparisonKey {
            parent: key_parent,
            name: NativeNameCoordinationKey {
                name: key_name,
                mode,
            },
        },
        parent,
        name: walked.name.into_boxed_os_str(),
        parent_byte_exact_lookup_proven: mode == NativeNameComparisonMode::Exact,
        entry,
        confined,
    })
}
