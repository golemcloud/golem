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

use super::{ClearEntry, clear_entry};
use pretty_assertions::assert_eq;
use test_r::test;

#[test]
fn the_windows_clear_accepts_only_canonical_local_drive_paths() {
    use super::windows::require_local_path;
    use std::path::Path;

    for path in [r"\\?\C:\", r"\\?\z:\some dir\restore", r"\\?\D:\UNC\share"] {
        require_local_path(
            &path.encode_utf16().collect::<Vec<_>>(),
            Path::new("restore"),
        )
        .unwrap();
    }
    for path in [
        r"\\?\UNC\server\share\restore",
        r"\\server\share\restore",
        r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\restore",
        r"\Device\HarddiskVolume1\restore",
        r"\\.\C:\restore",
        r"C:\restore",
        r"\\?\C:restore",
        r"\\?\1:\restore",
        r"\\?\C:/restore",
        r"\\?\C:",
        "",
    ] {
        let error = require_local_path(
            &path.encode_utf16().collect::<Vec<_>>(),
            Path::new("requested-root"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("requested-root"));
        assert!(
            error
                .to_string()
                .contains("only local paths are supported on Windows")
        );
    }
}

#[cfg(any(unix, windows))]
mod capabilities {
    use crate::filesystem_snapshot::backend::rustic::restore::destination::{
        ClearHook, Hooks, MOST_CLEAR_DEPTH, NoHook, is_empty, windows::walk,
    };
    use pretty_assertions::assert_eq;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_r::test;

    struct FailAfterOne(AtomicUsize);

    impl ClearHook for FailAfterOne {
        fn after_entry(&self) -> std::io::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::other("interrupted clear"))
        }
    }

    #[test]
    fn the_capability_clear_retries_a_partial_clear_and_keeps_the_root() {
        let into = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(into.path().join("nested/below")).unwrap();
        std::fs::write(into.path().join("nested/below/file"), b"partial").unwrap();
        std::fs::write(into.path().join("other"), b"leftover").unwrap();
        let hook = FailAfterOne(AtomicUsize::new(0));

        let interrupted = walk(into.path(), Hooks { hook: &hook }).unwrap_err();
        assert_eq!(interrupted.to_string(), "interrupted clear");
        assert_eq!(hook.0.load(Ordering::SeqCst), 1);
        assert!(!is_empty(into.path()).unwrap());
        walk(into.path(), Hooks { hook: &NoHook }).unwrap();
        assert!(into.path().is_dir());
        assert!(is_empty(into.path()).unwrap());
        walk(into.path(), Hooks { hook: &NoHook }).unwrap();
    }

    #[test]
    fn the_capability_clear_enforces_the_depth_limit() {
        for depth in [MOST_CLEAR_DEPTH, MOST_CLEAR_DEPTH + 1] {
            let into = tempfile::tempdir().unwrap();
            let deepest = (0..depth).fold(into.path().to_path_buf(), |path, _| path.join("d"));
            std::fs::create_dir_all(deepest).unwrap();
            let cleared = walk(into.path(), Hooks { hook: &NoHook });
            if depth == MOST_CLEAR_DEPTH {
                cleared.unwrap();
                assert!(is_empty(into.path()).unwrap());
            } else {
                assert_eq!(
                    cleared.unwrap_err().to_string(),
                    format!("the tree of the restore is deeper than {MOST_CLEAR_DEPTH} levels")
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_capability_clear_removes_links_without_touching_their_targets() {
        let parent = tempfile::tempdir().unwrap();
        let into = parent.path().join("into");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&into).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), b"unchanged").unwrap();
        std::os::unix::fs::symlink(&outside, into.join("directory-link")).unwrap();
        std::os::unix::fs::symlink(outside.join("kept"), into.join("file-link")).unwrap();
        std::os::unix::fs::symlink(outside.join("missing"), into.join("dangling-link")).unwrap();

        walk(&into, Hooks { hook: &NoHook }).unwrap();

        assert!(is_empty(&into).unwrap());
        assert_eq!(std::fs::read(outside.join("kept")).unwrap(), b"unchanged");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_clear_validates_the_opened_root_not_the_requested_path() {
        let into = tempfile::tempdir().unwrap();
        let root =
            cap_std::fs::Dir::open_ambient_dir(into.path(), cap_std::ambient_authority()).unwrap();

        super::super::windows::require_local_root(
            &root,
            std::path::Path::new(r"\\server\share\diagnostic-path"),
            Hooks { hook: &NoHook },
        )
        .unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_clear_removes_readonly_files_and_directories() {
        let into = tempfile::tempdir().unwrap();
        let nested = into.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let file = nested.join("file");
        std::fs::write(&file, b"partial").unwrap();
        for path in [&file, &nested] {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).unwrap();
        }

        super::super::clear(into.path()).unwrap();

        assert!(is_empty(into.path()).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_clear_preserves_readonly_attributes_of_an_outside_hard_link() {
        let parent = tempfile::tempdir().unwrap();
        let into = parent.path().join("into");
        std::fs::create_dir(&into).unwrap();
        let outside = parent.path().join("outside");
        std::fs::write(&outside, b"unchanged").unwrap();
        std::fs::hard_link(&outside, into.join("link")).unwrap();
        let mut permissions = std::fs::metadata(&outside).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&outside, permissions).unwrap();

        super::super::clear(&into).unwrap();

        assert!(is_empty(&into).unwrap());
        let file = std::fs::File::open(&outside).unwrap();
        assert!(file.metadata().unwrap().permissions().readonly());
        assert_eq!(std::fs::read(&outside).unwrap(), b"unchanged");
        let mut permissions = file.metadata().unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&outside, permissions).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_clear_removes_links_without_touching_their_targets() {
        let parent = tempfile::tempdir().unwrap();
        let into = parent.path().join("into");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&into).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), b"unchanged").unwrap();
        std::os::windows::fs::symlink_dir(&outside, into.join("directory-link")).unwrap();
        std::os::windows::fs::symlink_file(outside.join("kept"), into.join("file-link")).unwrap();
        std::os::windows::fs::symlink_file(outside.join("missing"), into.join("dangling-link"))
            .unwrap();

        super::super::clear(&into).unwrap();

        assert!(is_empty(&into).unwrap());
        assert_eq!(std::fs::read(outside.join("kept")).unwrap(), b"unchanged");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_clear_pins_open_directories_against_a_rename() {
        use std::ffi::OsStr;
        use std::path::Path;

        struct Rename;
        impl ClearHook for Rename {
            fn before_mode(&self, parent: &Path, name: &OsStr) {
                std::fs::rename(parent.join(name), parent.join("moved")).unwrap_err();
                assert!(parent.join(name).is_dir());
                assert!(!parent.join("moved").exists());
            }
        }
        let into = tempfile::tempdir().unwrap();
        std::fs::create_dir(into.path().join("nested")).unwrap();
        std::fs::write(into.path().join("nested/file"), b"partial").unwrap();

        super::super::clear_with(into.path(), &Rename).unwrap();

        assert!(is_empty(into.path()).unwrap());
    }
}

#[test]
fn the_clear_enters_only_a_directory_of_the_same_device_and_unlinks_each_other_entry() {
    assert_eq!(
        [
            clear_entry(true, true),
            clear_entry(true, false),
            clear_entry(false, true),
            clear_entry(false, false),
        ],
        [
            ClearEntry::ChmodThenEnter,
            ClearEntry::OtherDevice,
            ClearEntry::Unlink,
            ClearEntry::Unlink,
        ]
    );
}

#[cfg(unix)]
mod unix {
    use crate::filesystem_snapshot::backend::rustic::restore::destination::{
        ClearHook, MOST_CLEAR_DEPTH, clear, clear_with, is_empty,
    };
    use pretty_assertions::assert_eq;
    use std::ffi::OsStr;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use test_r::test;

    /// The entries below `root`, each with its kind, its mode, and the content of a file, in the
    /// order of the paths.
    fn listing(root: &Path) -> Vec<(PathBuf, &'static str, u32, Vec<u8>)> {
        fn walk(
            root: &Path,
            directory: &Path,
            listed: &mut Vec<(PathBuf, &'static str, u32, Vec<u8>)>,
        ) {
            let mut entries = std::fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            entries.sort();
            entries.into_iter().for_each(|path| {
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                let mode = metadata.permissions().mode() & 0o7777;
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if metadata.is_dir() {
                    listed.push((relative, "dir", mode, Vec::new()));
                    walk(root, &path, listed);
                } else if metadata.file_type().is_symlink() {
                    listed.push((relative, "link", 0, Vec::new()));
                } else {
                    listed.push((relative, "file", mode, std::fs::read(&path).unwrap()));
                }
            });
        }
        let mut listed = Vec::new();
        walk(root, root, &mut listed);
        listed
    }

    /// Gives a parent directory with `into` and its sibling `outside`, which holds a file and a
    /// directory at mode 0555 with a file in it.
    fn into_and_outside() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let parent = tempfile::tempdir().unwrap();
        let into = parent.path().join("into");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&into).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file"), b"outside").unwrap();
        std::fs::create_dir(outside.join("locked")).unwrap();
        std::fs::write(outside.join("locked/kept"), b"kept").unwrap();
        std::fs::set_permissions(
            outside.join("locked"),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        (parent, into, outside)
    }

    /// Gives back the owner permissions of each directory below `root`, so a temporary directory
    /// can go.
    fn unlock(root: &Path) {
        if let Ok(entries) = std::fs::read_dir(root) {
            entries.flatten().for_each(|entry| {
                let path = entry.path();
                if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                    unlock(&path);
                }
            });
        }
    }

    #[test]
    fn the_clear_of_into_never_follows_a_link() {
        let (parent, into, outside) = into_and_outside();
        let before = listing(&outside);
        symlink("/", into.join("x")).unwrap();
        symlink("../outside", into.join("y")).unwrap();
        symlink("../outside/file", into.join("z")).unwrap();
        std::fs::create_dir(into.join("d")).unwrap();
        symlink("../../outside", into.join("d/w")).unwrap();
        std::fs::write(into.join("d/file"), b"inside").unwrap();

        let cleared = clear(&into).map_err(|error| error.to_string());

        assert_eq!(
            (cleared, is_empty(&into).unwrap(), listing(&outside)),
            (Ok(()), true, before)
        );
        unlock(parent.path());
    }

    #[test]
    fn the_clear_removes_directories_at_modes_0555_0444_and_0000() {
        let parent = tempfile::tempdir().unwrap();
        let into = parent.path().join("into");
        std::fs::create_dir(&into).unwrap();
        let modes = platform::CLEAR_MODES;
        modes.iter().for_each(|mode| {
            let directory = into.join(format!("d{mode:o}"));
            std::fs::create_dir(&directory).unwrap();
            std::fs::create_dir(directory.join("below")).unwrap();
            std::fs::write(directory.join("below/file"), b"file").unwrap();
            std::fs::set_permissions(
                directory.join("below"),
                std::fs::Permissions::from_mode(*mode),
            )
            .unwrap();
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(*mode)).unwrap();
        });
        // A process that may read and write any directory lists each of them, and then the modes
        // test nothing. The case holds only when the process cannot list a directory at 0o444
        // below one at 0o555.
        let unlistable = std::fs::read_dir(into.join("d444/below")).is_err();
        let privileged = std::fs::write(into.join("d555/probe"), b"probe").is_ok();

        let cleared = clear(&into).map_err(|error| error.to_string());

        assert_eq!(
            (cleared, is_empty(&into).unwrap(), unlistable || privileged),
            (Ok(()), true, true)
        );
        if privileged {
            eprintln!("the process may write any directory, so the modes test nothing here");
        }
        unlock(parent.path());
    }

    #[test]
    fn the_clear_refuses_a_tree_deeper_than_the_limit() {
        let parent = tempfile::tempdir().unwrap();
        let into = parent.path().join("into");
        let deepest = (0..=MOST_CLEAR_DEPTH).fold(into.clone(), |path, _| path.join("d"));
        std::fs::create_dir_all(&deepest).unwrap();
        let shallow = tempfile::tempdir().unwrap();
        let limit =
            (0..MOST_CLEAR_DEPTH).fold(shallow.path().to_path_buf(), |path, _| path.join("d"));
        std::fs::create_dir_all(&limit).unwrap();

        let deep = clear(&into).map_err(|error| error.to_string());
        let at_the_limit = clear(shallow.path()).map_err(|error| error.to_string());

        assert_eq!(
            (deep, at_the_limit, is_empty(shallow.path()).unwrap()),
            (
                Err(format!(
                    "the tree of the restore is deeper than {MOST_CLEAR_DEPTH} levels"
                )),
                Ok(()),
                true
            )
        );
    }

    /// A hook that swaps the directory `name` of `into` for a link to `target` at one point of the
    /// walk, and moves the directory to `moved`.
    struct Swap {
        name: &'static str,
        target: PathBuf,
        moved: PathBuf,
        at_mode: bool,
        done: Mutex<bool>,
    }

    impl Swap {
        fn swap(&self, parent: &Path, name: &OsStr) {
            let mut done = self.done.lock().unwrap();
            if !*done && name == self.name {
                std::fs::rename(parent.join(name), &self.moved).unwrap();
                symlink(&self.target, parent.join(name)).unwrap();
                *done = true;
            }
        }
    }

    impl ClearHook for Swap {
        fn before_open(&self, parent: &Path, name: &OsStr) {
            if !self.at_mode {
                self.swap(parent, name);
            }
        }

        fn before_mode(&self, parent: &Path, name: &OsStr) {
            if self.at_mode {
                self.swap(parent, name);
            }
        }
    }

    #[test]
    fn a_directory_swapped_for_a_link_before_its_open_fails_the_clear_and_changes_nothing_outside()
    {
        let (parent, into, outside) = into_and_outside();
        std::fs::create_dir(into.join("d")).unwrap();
        let before = listing(&outside);
        let swap = Swap {
            name: "d",
            target: outside.join("locked"),
            moved: parent.path().join("moved"),
            at_mode: false,
            done: Mutex::new(false),
        };

        let cleared = clear_with(&into, &swap);

        assert_eq!((cleared.is_err(), listing(&outside)), (true, before));
        unlock(parent.path());
    }

    #[cfg(target_os = "linux")]
    mod platform {
        use super::*;
        use pretty_assertions::assert_eq;
        use test_r::test;

        pub(super) const CLEAR_MODES: &[u32] = &[0o555, 0o444, 0o000];

        #[test]
        fn a_directory_swapped_after_its_open_gets_the_mode_and_its_link_target_does_not() {
            let (parent, into, outside) = into_and_outside();
            // A directory moves to another parent only with write permission on it.
            std::fs::create_dir(into.join("d")).unwrap();
            std::fs::set_permissions(into.join("d"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let moved = parent.path().join("moved");
            let swap = Swap {
                name: "d",
                target: outside.join("locked"),
                moved: moved.clone(),
                at_mode: true,
                done: Mutex::new(false),
            };
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;

            let cleared = clear_with(&into, &swap);

            assert_eq!(
                (
                    cleared.is_err(),
                    mode(&outside.join("locked")),
                    mode(&moved),
                    std::fs::read(outside.join("locked/kept")).unwrap()
                ),
                (true, 0o555, 0o700, b"kept".to_vec())
            );
            unlock(parent.path());
        }
    }

    #[cfg(not(target_os = "linux"))]
    mod platform {
        pub(super) const CLEAR_MODES: &[u32] = &[0o555, 0o444];
    }
}
