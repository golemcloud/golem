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

use super::{ClearEntry, Hooks, MOST_CLEAR_DEPTH, clear_entry};
#[cfg(not(windows))]
use cap_fs_ext::DirExt;
use cap_fs_ext::MetadataExt;
use cap_std::fs::Dir;
use std::ffi::OsString;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

struct Level {
    directory: Dir,
    path: PathBuf,
    names: std::vec::IntoIter<OsString>,
}

impl Level {
    fn new(directory: Dir, path: PathBuf) -> std::io::Result<Self> {
        let names = directory
            .entries()?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        Ok(Self {
            directory,
            path,
            names: names.into_iter(),
        })
    }
}

pub(super) fn walk(into: &Path, hooks: Hooks<'_>) -> std::io::Result<()> {
    let root = Dir::open_ambient_dir(into, cap_std::ambient_authority())?;
    #[cfg(windows)]
    require_local_root(&root, into, hooks)?;
    let device = root.dir_metadata()?.dev();
    let stack = vec![Level::new(root, into.to_path_buf())?];
    match std::iter::repeat(()).try_fold(stack, |stack, ()| step(stack, device, hooks)) {
        ControlFlow::Break(result) => result,
        ControlFlow::Continue(_) => Ok(()),
    }
}

fn step(
    mut stack: Vec<Level>,
    device: u64,
    hooks: Hooks<'_>,
) -> ControlFlow<std::io::Result<()>, Vec<Level>> {
    let depth = stack.len();
    let Some(level) = stack.last_mut() else {
        return ControlFlow::Break(Ok(()));
    };
    match level.names.next() {
        Some(name) => match entered(level, &name, device, depth, hooks) {
            Ok(Some(below)) => {
                stack.push(below);
                ControlFlow::Continue(stack)
            }
            Ok(None) => match hooks.after_entry() {
                Ok(()) => ControlFlow::Continue(stack),
                Err(error) => ControlFlow::Break(Err(error)),
            },
            Err(error) => ControlFlow::Break(Err(error)),
        },
        None => {
            let done = stack.pop().unwrap();
            if stack.is_empty() {
                return ControlFlow::Break(Ok(()));
            }
            match remove_directory(done.directory).and_then(|()| hooks.after_entry()) {
                Ok(()) => ControlFlow::Continue(stack),
                Err(error) => ControlFlow::Break(Err(error)),
            }
        }
    }
}

fn entered(
    level: &Level,
    name: &std::ffi::OsStr,
    device: u64,
    depth: usize,
    hooks: Hooks<'_>,
) -> std::io::Result<Option<Level>> {
    let metadata = level.directory.symlink_metadata(name)?;
    if metadata.is_dir() && !metadata.is_symlink() {
        hooks.before_open(&level.path, name);
        let below = open_directory(&level.directory, Path::new(name))?;
        reject_unknown_reparse_point(&below)?;
        let metadata = below.dir_metadata()?;
        match clear_entry(true, metadata.dev() == device) {
            ClearEntry::OtherDevice => {
                return Err(std::io::Error::other(format!(
                    "the directory {} of the restore is on another device",
                    level.path.join(name).display()
                )));
            }
            ClearEntry::ChmodThenEnter if depth > MOST_CLEAR_DEPTH => {
                return Err(std::io::Error::other(format!(
                    "the tree of the restore is deeper than {MOST_CLEAR_DEPTH} levels"
                )));
            }
            _ => {}
        }
        hooks.before_mode(&level.path, name);
        Level::new(below, level.path.join(name)).map(Some)
    } else {
        remove_leaf(&level.directory, Path::new(name))?;
        Ok(None)
    }
}

pub(super) fn require_local_path(path: &[u16], into: &Path) -> std::io::Result<()> {
    if matches!(path, [92, 92, 63, 92, 65..=90 | 97..=122, 58, 92, ..]) {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "the restore destination {} is not supported: only local paths are supported on Windows",
                into.display()
            ),
        ))
    }
}

#[cfg(windows)]
pub(super) fn require_local_root(root: &Dir, into: &Path, hooks: Hooks<'_>) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };

    #[cfg(test)]
    if let Some(path) = hooks.hook.final_root_path(root) {
        return require_local_path(&path, into);
    }
    #[cfg(not(test))]
    let _ = hooks;

    let mut path = vec![0u16; 32768];
    // SAFETY: root stays open and the buffer holds the supplied number of UTF-16 code units.
    // The final path resolves mapped drives and links, unlike the requested path.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            root.as_raw_handle(),
            path.as_mut_ptr(),
            path.len() as u32,
            FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
        )
    } as usize;
    if length == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if length >= path.len() {
        return Err(std::io::Error::other(format!(
            "the final path of restore destination {} exceeds the path buffer",
            into.display()
        )));
    }
    require_local_path(&path[..length], into)
}

#[cfg(windows)]
fn reject_unknown_reparse_point(
    file: &impl std::os::windows::io::AsRawHandle,
) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo,
        GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::SystemServices::{
        IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
    };

    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the handle stays open and info has the size and layout required by this class.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && !matches!(
            info.ReparseTag,
            IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT
        )
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "the restore destination contains an unsupported reparse point",
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn reject_unknown_reparse_point<T>(_file: &T) -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn open_directory(parent: &Dir, name: &Path) -> std::io::Result<Dir> {
    use cap_fs_ext::OpenOptionsFollowExt;
    use cap_std::fs::{OpenOptions, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let mut options = OpenOptions::new();
    options
        .access_mode(DELETE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .follow(cap_fs_ext::FollowSymlinks::No);
    let file = parent.open_with(name, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.is_symlink() {
        return Err(std::io::Error::other(
            "a restore destination directory became a file or link",
        ));
    }
    Ok(Dir::from_std_file(file.into_std()))
}

#[cfg(not(windows))]
fn open_directory(parent: &Dir, name: &Path) -> std::io::Result<Dir> {
    parent.open_dir_nofollow(name)
}

#[cfg(windows)]
fn remove_directory(directory: Dir) -> std::io::Result<()> {
    delete_opened(&directory)
}

#[cfg(not(windows))]
fn remove_directory(directory: Dir) -> std::io::Result<()> {
    directory.remove_open_dir()
}

#[cfg(windows)]
fn remove_leaf(parent: &Dir, name: &Path) -> std::io::Result<()> {
    use cap_fs_ext::OpenOptionsFollowExt;
    use cap_std::fs::{OpenOptions, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    // Delete the opened name without changing attributes shared by its other hard links.
    // No delete sharing pins it against renames; OPEN_REPARSE_POINT never opens a link's target.
    let mut options = OpenOptions::new();
    options
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .follow(cap_fs_ext::FollowSymlinks::No);
    let file = parent.open_with(name, &options)?;
    let metadata = file.metadata()?;
    reject_unknown_reparse_point(&file)?;
    if metadata.is_dir() && !metadata.is_symlink() {
        return Err(std::io::Error::other(
            "a restore destination entry became a directory",
        ));
    }
    delete_opened(&file)
}

#[cfg(windows)]
fn delete_opened(file: &impl std::os::windows::io::AsRawHandle) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX, FileDispositionInfoEx,
        SetFileInformationByHandle,
    };

    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: the handle remains open and disposition is valid for the supplied class and size.
    let removed = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            std::ptr::from_ref(&disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    if removed == 0 {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        };

        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
        ) {
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, error))
        } else {
            Err(error)
        }
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn remove_leaf(parent: &Dir, name: &Path) -> std::io::Result<()> {
    parent.remove_file_or_symlink(name)
}
