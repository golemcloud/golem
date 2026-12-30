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
use crate::filesystem::sandbox::host_adapter::sandbox_provisioning::{
    SandboxFilesystemName, SandboxFilesystemProvisioning,
};
use crate::filesystem::sandbox::{
    FilesystemStorageError, SandboxAccessMode, SandboxDirectory, SandboxFile,
    SandboxFileDisposition, SandboxFilesystem, SandboxFilesystemAdapter as _, SandboxFlushLevel,
    SandboxHandle, SandboxObjectKind, SandboxOpenOptions, SandboxPath, SandboxReadRange,
    SandboxSymlinkTarget, SandboxTimeChange, SandboxTimeChanges, SandboxWritePlacement,
};
use crate::services::golem_config::FilesystemStorageMode;
use bytes::Bytes;
use golem_common::model::RetryConfig;
use std::time::{Duration, SystemTime};
use test_r::test;

type Outcome<T> = std::result::Result<T, FilesystemStorageError>;

/// A sandbox with files that the agent has. The tests change the agent's files directly on disk.
struct Sandbox {
    filesystem: SandboxFilesystem,
    _storage: tempfile::TempDir,
}

/// One invocation of a tool, with its root directory.
struct Invocation<'a> {
    filesystem: &'a SandboxFilesystem,
    view: Arc<ToolView>,
    root: SandboxDirectory,
}

impl Sandbox {
    async fn new() -> Self {
        let storage = tempfile::tempdir().unwrap();
        let provisioning = SandboxFilesystemProvisioning::new(
            &FilesystemStorageMode::Directory {
                root: storage.path().into(),
            },
            RetryConfig::default(),
        )
        .unwrap();
        let name = SandboxFilesystemName::new(
            "environment".to_string(),
            "component".to_string(),
            "agent".to_string(),
        )
        .unwrap();
        Self {
            filesystem: provisioning.create_fresh(name).await.unwrap(),
            _storage: storage,
        }
    }

    fn agent_path(&self, path: &str) -> PathBuf {
        self.filesystem.root().join(path)
    }

    fn agent_writes(&self, path: &str, contents: &str) {
        let path = self.agent_path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn agent_reads(&self, path: &str) -> String {
        std::fs::read_to_string(self.agent_path(path)).unwrap()
    }

    fn agent_makes_directory(&self, path: &str) {
        std::fs::create_dir_all(self.agent_path(path)).unwrap();
    }

    #[cfg(unix)]
    fn agent_links(&self, path: &str, target: &str) {
        std::os::unix::fs::symlink(target, self.agent_path(path)).unwrap();
    }

    #[cfg(unix)]
    fn agent_moves(&self, from: &str, to: &str) {
        std::fs::rename(self.agent_path(from), self.agent_path(to)).unwrap();
    }

    /// How many invocations have something on disk.
    fn invocations_on_disk(&self) -> usize {
        std::fs::read_dir(self.agent_path("..").join(INVOCATIONS_DIRECTORY))
            .map_or(0, |entries| entries.count())
    }

    fn invocation(&self, sees_agent_files: bool) -> Invocation<'_> {
        self.invocation_of("shell", sees_agent_files)
    }

    fn invocation_of(&self, tool: &str, sees_agent_files: bool) -> Invocation<'_> {
        let view = self.filesystem.tool_view(tool, sees_agent_files);
        Invocation {
            filesystem: &self.filesystem,
            root: self.filesystem.tool_view_root(Arc::clone(&view)).unwrap(),
            view,
        }
    }

    /// An invocation of the tool `shell`.
    fn tool(&self) -> Invocation<'_> {
        self.invocation(true)
    }
}

impl Invocation<'_> {
    fn at(&self, path: &str) -> SandboxPath {
        SandboxPath::at(self.root.clone(), path)
    }

    async fn open_at(
        &self,
        path: SandboxPath,
        options: SandboxOpenOptions,
    ) -> Outcome<SandboxHandle> {
        self.filesystem.open(path, options).await
    }

    async fn file_at(&self, path: SandboxPath, access: SandboxAccessMode) -> Outcome<SandboxFile> {
        let options = SandboxOpenOptions::Existing {
            expected: SandboxObjectKind::File,
            access,
            follow: SandboxFollow::Yes,
        };
        match self.open_at(path, options).await? {
            SandboxHandle::File(file) => Ok(file),
            SandboxHandle::Directory(_) => panic!("a file open gave a directory"),
        }
    }

    async fn read_at(&self, path: SandboxPath) -> Outcome<String> {
        let file = self.file_at(path, SandboxAccessMode::Read).await?;
        let range = SandboxReadRange {
            offset: 0,
            length: 100,
        };
        let bytes = self.filesystem.read(&file, range).await?;
        Ok(String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn read(&self, path: &str) -> Outcome<String> {
        self.read_at(self.at(path)).await
    }

    async fn write_at(&self, path: SandboxPath, contents: &'static str) -> Outcome<()> {
        let options = SandboxOpenOptions::File {
            access: SandboxAccessMode::Write,
            disposition: SandboxFileDisposition::CreateOrTruncate,
            follow: SandboxFollow::Yes,
        };
        let SandboxHandle::File(file) = self.open_at(path, options).await? else {
            panic!("a file open gave a directory")
        };
        self.filesystem
            .write(
                &file,
                SandboxWritePlacement::At(0),
                Bytes::from_static(contents.as_bytes()),
            )
            .await?
            .result
    }

    async fn write(&self, path: &str, contents: &'static str) -> Outcome<()> {
        self.write_at(self.at(path), contents).await
    }

    async fn directory_at(&self, path: SandboxPath) -> Outcome<SandboxDirectory> {
        let options = SandboxOpenOptions::Existing {
            expected: SandboxObjectKind::Directory,
            access: SandboxAccessMode::Read,
            follow: SandboxFollow::Yes,
        };
        match self.open_at(path, options).await? {
            SandboxHandle::Directory(directory) => Ok(directory),
            SandboxHandle::File(_) => panic!("a directory open gave a file"),
        }
    }

    async fn directory(&self, path: &str) -> Outcome<SandboxDirectory> {
        self.directory_at(self.at(path)).await
    }

    async fn list(&self, path: &str) -> Vec<String> {
        let directory = self.directory(path).await.unwrap();
        let mut names = self
            .filesystem
            .read_directory(&directory)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| {
                let suffix = match entry.kind {
                    SandboxObjectKind::Directory => "/",
                    SandboxObjectKind::Symlink => "@",
                    SandboxObjectKind::File => "",
                };
                format!("{}{suffix}", entry.name.to_string_lossy())
            })
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    async fn make_directory(&self, path: &str) -> Outcome<()> {
        self.filesystem.create_directory(self.at(path)).await
    }

    async fn rename(&self, from: &str, to: &str) -> Outcome<()> {
        self.filesystem.rename(self.at(from), self.at(to)).await
    }

    async fn hard_link(&self, from: &str, to: &str) -> Outcome<()> {
        self.filesystem.hard_link(self.at(from), self.at(to)).await
    }

    async fn kind(&self, path: &str) -> Outcome<SandboxObjectKind> {
        self.filesystem
            .get_path_attributes(self.at(path), SandboxFollow::Yes)
            .await
            .map(|attributes| attributes.kind)
    }
}

/// Why an operation failed. A refusal must not count as a failure of the storage, which would end
/// the filesystem of the agent.
#[track_caller]
fn refusal<T>(outcome: Outcome<T>) -> Option<ViewRefusal> {
    let Err(error) = outcome else {
        panic!("the operation must fail")
    };
    assert!(!error.is_terminal_failure(), "{error}");
    error.view_refusal()
}

#[track_caller]
fn failure<T>(outcome: Outcome<T>) -> ErrorKind {
    let Err(error) = outcome else {
        panic!("the operation must fail")
    };
    assert!(!error.is_terminal_failure(), "{error}");
    error.io_kind().expect("an I/O error")
}

#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn a_path_gives_the_private_file_or_the_file_of_the_agent() {
    let sandbox = Sandbox::new().await;
    for parent in ["tmp", "etc", "mnt"] {
        sandbox.agent_writes(&format!("{parent}/shell/hidden"), "hidden");
        sandbox.agent_writes(&format!("{parent}/shellx/file"), "agent");
        sandbox.agent_writes(&format!("{parent}/file"), "agent");
    }
    sandbox.agent_writes("workspace/tmp/shell/file", "agent");
    sandbox.agent_writes("shell/file", "agent");
    sandbox.agent_links("workspace/to-tool", "../tmp/shell");
    sandbox.agent_links("workspace/to-hidden", "../etc/shell/hidden");
    sandbox.agent_links("workspace/to-tmp", "../tmp");
    let tool = sandbox.tool();
    tool.write("tmp/shell/file", "private").await.unwrap();

    let expected = [
        ("tmp/shell/file", Some("private")),
        ("./tmp/./shell/file", Some("private")),
        ("workspace/../tmp/shell/file", Some("private")),
        ("tmp/shell/../shell/file", Some("private")),
        ("workspace/to-tool/file", Some("private")),
        ("workspace/to-tmp/shell/file", Some("private")),
        ("tmp/shell/hidden", None),
        ("etc/shell/hidden", None),
        ("mnt/shell/hidden", None),
        ("workspace/to-tool/hidden", None),
        ("workspace/to-hidden", None),
        ("workspace/to-tmp/shell/hidden", None),
        ("tmp/file", Some("agent")),
        ("etc/file", Some("agent")),
        ("mnt/file", Some("agent")),
        ("tmp/shellx/file", Some("agent")),
        ("tmp/shell/../file", Some("agent")),
        ("workspace/tmp/shell/file", Some("agent")),
        ("shell/file", Some("agent")),
    ];
    for (path, contents) in expected {
        match (tool.read(path).await, contents) {
            (Ok(found), Some(contents)) => assert_eq!(found, contents, "{path}"),
            (outcome, None) => assert_eq!(failure(outcome), ErrorKind::NotFound, "{path}"),
            (Err(error), Some(_)) => panic!("{path}: {error}"),
        }
    }
    for parent in ["tmp", "etc", "mnt"] {
        assert_eq!(
            sandbox.agent_reads(&format!("{parent}/shell/hidden")),
            "hidden"
        );
        assert!(!sandbox.agent_path(&format!("{parent}/shell/file")).exists());
    }
}

#[test]
#[test_r::timeout("30s")]
async fn paths_cannot_leave_the_root_of_the_view() {
    let sandbox = Sandbox::new().await;
    let tool = sandbox.tool();
    tool.write("tmp/shell/file", "private").await.unwrap();
    for path in [
        "../agent/tmp",
        "tmp/../../agent",
        "tmp/shell/../../..",
        "/tmp/shell/file",
    ] {
        let Err(error) = tool.read(path).await else {
            panic!("{path} must fail")
        };
        assert!(error.is_sandbox_escape(), "{path}: {error}");
    }
}

#[test]
#[test_r::timeout("30s")]
async fn each_invocation_has_empty_private_directories_which_its_removal_deletes() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("tmp/shell/hidden", "hidden");
    let first = sandbox.tool();
    let second = sandbox.tool();
    for tool in [&first, &second] {
        assert_eq!(tool.list("tmp/shell").await, Vec::<String>::new());
    }
    first.write("tmp/shell/file", "first").await.unwrap();
    second.write("tmp/shell/file", "second").await.unwrap();
    assert_eq!(first.read("tmp/shell/file").await.unwrap(), "first");
    assert_eq!(sandbox.invocations_on_disk(), 2);

    sandbox
        .filesystem
        .remove_private_directories(Arc::clone(&first.view))
        .await
        .unwrap();
    assert_eq!(sandbox.invocations_on_disk(), 1);
    assert_eq!(second.read("tmp/shell/file").await.unwrap(), "second");
    assert_eq!(sandbox.agent_reads("tmp/shell/hidden"), "hidden");
}

#[test]
#[test_r::timeout("30s")]
async fn reading_attributes_creates_nothing() {
    let sandbox = Sandbox::new().await;
    let tool = sandbox.tool();
    for path in ["tmp", "tmp/shell", "etc/shell", "mnt/shell", "tmp/shell/."] {
        assert_eq!(
            tool.kind(path).await.unwrap(),
            SandboxObjectKind::Directory,
            "{path}"
        );
        let resolved = sandbox
            .filesystem
            .resolve_path_target(tool.at(path))
            .await
            .unwrap();
        assert!(resolved.target_directory_id().is_some(), "{path}");
        sandbox
            .filesystem
            .set_path_times(
                tool.at(path),
                SandboxFollow::Yes,
                SandboxTimeChanges {
                    accessed: SandboxTimeChange::Keep,
                    modified: SandboxTimeChange::Set(SystemTime::UNIX_EPOCH),
                },
            )
            .await
            .unwrap();
    }
    for path in ["tmp/shell/file", "tmp/file"] {
        assert_eq!(failure(tool.kind(path).await), ErrorKind::NotFound);
    }
    assert_eq!(sandbox.invocations_on_disk(), 0);
    assert!(!sandbox.agent_path("tmp").exists());
}

#[test]
#[test_r::timeout("30s")]
async fn a_missing_parent_of_the_agent_is_shown_and_is_created_only_for_a_file_in_it() {
    let sandbox = Sandbox::new().await;
    let tool = sandbox.tool();
    let opened_before = tool.directory("tmp").await.unwrap();
    tool.write("tmp/shell/file", "private").await.unwrap();
    assert_eq!(tool.list("tmp").await, ["shell/"]);
    assert_eq!(tool.list(".").await, ["etc/", "mnt/", "tmp/"]);
    assert_eq!(failure(tool.read("tmp/missing").await), ErrorKind::NotFound);
    assert_eq!(
        failure(sandbox.filesystem.unlink_file(tool.at("tmp/missing")).await),
        ErrorKind::NotFound
    );
    assert_eq!(
        failure(tool.make_directory("tmp").await),
        ErrorKind::AlreadyExists
    );
    assert!(!sandbox.agent_path("tmp").exists());

    let in_opened = |path: &str| SandboxPath::at(opened_before.clone(), path);
    tool.write_at(in_opened("file"), "agent").await.unwrap();
    assert_eq!(sandbox.agent_reads("tmp/file"), "agent");
    assert!(!sandbox.agent_path("tmp/shell").exists());
    assert_eq!(tool.read("tmp/file").await.unwrap(), "agent");
    assert_eq!(
        tool.read_at(in_opened("shell/file")).await.unwrap(),
        "private"
    );
    assert_eq!(
        sandbox
            .filesystem
            .read_directory(&opened_before)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn a_symlinked_parent_holds_the_private_directory_at_each_of_its_paths() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("data/t/shell/hidden", "hidden");
    sandbox.agent_writes("data/t/file", "agent");
    sandbox.agent_links("tmp", "data/t");
    let tool = sandbox.tool();
    tool.write("tmp/shell/file", "private").await.unwrap();
    for path in ["tmp/shell/file", "data/t/shell/file"] {
        assert_eq!(tool.read(path).await.unwrap(), "private", "{path}");
    }
    assert_eq!(
        failure(tool.read("data/t/shell/hidden").await),
        ErrorKind::NotFound
    );
    assert_eq!(tool.read("tmp/file").await.unwrap(), "agent");
    assert_eq!(tool.read("tmp/../t/file").await.unwrap(), "agent");
    for path in ["tmp", "data/t"] {
        assert_eq!(tool.list(path).await, ["file", "shell/"], "{path}");
    }
    for path in ["tmp", "data/t", "data"] {
        assert_eq!(
            refusal(tool.rename(path, "moved").await),
            Some(ViewRefusal::Busy),
            "{path}"
        );
    }
}

#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn a_symlink_on_the_way_to_a_parent_cannot_be_removed() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("data/t/shell/hidden", "hidden");
    sandbox.agent_links("way", "data/t");
    sandbox.agent_links("tmp", "way");
    sandbox.agent_links("other", "data/t");
    let tool = sandbox.tool();
    assert_eq!(
        refusal(tool.rename("way", "moved").await),
        Some(ViewRefusal::Busy)
    );
    assert_eq!(
        refusal(sandbox.filesystem.unlink_file(tool.at("way")).await),
        Some(ViewRefusal::Busy)
    );
    tool.rename("other", "moved").await.unwrap();
    assert_eq!(
        failure(tool.read("data/t/shell/hidden").await),
        ErrorKind::NotFound
    );
}

/// Each `tmp` in the target leads through the link again, so the walk would not end in any
/// practical time without a limit of its steps.
#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn a_parent_that_leads_through_itself_ends_the_walk() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_links("tmp", "tmp/../tmp/../missing");
    let tool = sandbox.tool();
    assert_eq!(
        failure(tool.read("tmp/shell/file").await),
        ErrorKind::InvalidFilename
    );
    assert_eq!(failure(tool.kind("tmp").await), ErrorKind::InvalidFilename);
    tool.write("file", "agent").await.unwrap();
}

/// The directory of the agent is on a filesystem that keeps names apart that differ in case.
#[cfg(target_os = "linux")]
#[test]
#[test_r::timeout("30s")]
async fn a_name_that_differs_in_case_names_a_file_of_the_agent() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("tmp/SHELL/file", "agent");
    sandbox.agent_writes("TMP/shell/file", "agent");
    let tool = sandbox.tool();
    for path in ["tmp/SHELL/file", "TMP/shell/file"] {
        assert_eq!(tool.read(path).await.unwrap(), "agent", "{path}");
    }
    tool.write("tmp/Shell", "new").await.unwrap();
    assert_eq!(sandbox.agent_reads("tmp/Shell"), "new");
    assert_eq!(tool.list("tmp").await, ["SHELL/", "Shell", "shell/"]);
    assert_eq!(tool.list(".").await, ["TMP/", "etc/", "mnt/", "tmp/"]);
}

#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn a_namespace_operation_names_the_symlink_before_a_separator() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_makes_directory("data/d");
    sandbox.agent_makes_directory("workspace");
    sandbox.agent_links("workspace/link", "../data/d");
    let tool = sandbox.tool();
    let target = sandbox
        .filesystem
        .resolve_path_target(tool.at("workspace/link/"))
        .await
        .unwrap()
        .target();
    assert_eq!(
        failure(sandbox.filesystem.remove_directory(target).await),
        ErrorKind::NotADirectory
    );
    assert!(sandbox.agent_path("data/d").exists());
}

/// The agent can make `/tmp` a symlink that leads nowhere in the view: to a hidden directory, out
/// of the sandbox, to itself, or to a missing directory.
#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn a_parent_that_leads_nowhere_still_shows_the_private_directory() {
    for target in ["etc/shell/inside", "/etc", "tmp", "tmp/x", "missing"] {
        let sandbox = Sandbox::new().await;
        sandbox.agent_writes("etc/shell/inside/hidden", "hidden");
        sandbox.agent_links("tmp", target);
        let tool = sandbox.tool();
        tool.write("tmp/shell/file", "private").await.unwrap();
        assert_eq!(tool.read("tmp/shell/file").await.unwrap(), "private");
        assert_eq!(tool.list("tmp").await, ["shell/"], "{target}");
        assert_eq!(failure(tool.read("tmp/hidden").await), ErrorKind::NotFound);
        assert_eq!(
            refusal(tool.write("tmp/other", "x").await),
            Some(ViewRefusal::ReadOnly),
            "{target}"
        );
        assert_eq!(
            std::fs::read_dir(sandbox.agent_path("etc/shell/inside"))
                .unwrap()
                .count(),
            1,
            "{target}"
        );
    }
}

#[test]
#[test_r::timeout("30s")]
async fn listings_show_the_private_directory_in_place_of_the_hidden_one() {
    let sandbox = Sandbox::new().await;
    // The hidden entry is a file, and the shown one is a directory.
    sandbox.agent_writes("tmp/shell", "hidden");
    sandbox.agent_writes("tmp/other", "agent");
    sandbox.agent_writes("readme", "agent");
    sandbox.agent_writes("workspace/shell", "agent");
    let tool = sandbox.tool();
    assert_eq!(
        tool.list(".").await,
        ["etc/", "mnt/", "readme", "tmp/", "workspace/"]
    );
    assert_eq!(tool.list("tmp").await, ["other", "shell/"]);
    assert_eq!(tool.list("workspace").await, ["shell"]);
    assert_eq!(tool.list("etc").await, ["shell/"]);
}

#[test]
#[test_r::timeout("30s")]
async fn a_hard_link_of_a_hidden_file_stays_visible() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("tmp/shell", "agent");
    std::fs::hard_link(
        sandbox.agent_path("tmp/shell"),
        sandbox.agent_path("tmp/linked"),
    )
    .unwrap();
    let tool = sandbox.tool();
    assert_eq!(tool.list("tmp").await, ["linked", "shell/"]);
    assert_eq!(tool.read("tmp/linked").await.unwrap(), "agent");
}

/// Some filesystems find an entry by a name that no listing gives, such as `SHELL~1`.
#[test]
fn an_alias_of_a_hidden_file_is_not_a_hard_link_of_it() {
    let linked = ["shell", "linked"].as_slice();
    for (links, name, is_other_entry) in [
        (linked, "linked", true),
        (linked, "LINKED", true),
        (linked, "SHELL", false),
        (&["shell"], "SHELL~1", false),
        // The alias can belong to each of the entries.
        (linked, "SHELL~1", false),
        // Another file is at the name now.
        (&[], "linked", false),
    ] {
        let links: Vec<_> = links.iter().map(OsString::from).collect();
        assert_eq!(
            find_two_entries(&links, OsStr::new(name), OsStr::new("shell")),
            is_other_entry,
            "{name} in {links:?}"
        );
    }
}

#[test]
fn a_listing_hides_one_entry_unless_it_does_not_tell_which() {
    let storage = tempfile::tempdir().unwrap();
    std::fs::write(storage.path().join("shell"), "agent").unwrap();
    for link in ["linked", "second"] {
        std::fs::hard_link(storage.path().join("shell"), storage.path().join(link)).unwrap();
    }
    std::fs::write(storage.path().join("other"), "agent").unwrap();
    let directory =
        cap_std::fs::Dir::open_ambient_dir(storage.path(), cap_std::ambient_authority()).unwrap();
    // A listing without `shell` stands for a filesystem that finds an entry by an unlisted name.
    for (listed, shown, hidden) in [
        (
            ["shell", "linked", "other"].as_slice(),
            "shell",
            ["shell"].as_slice(),
        ),
        (&["linked", "other"], "shell", &["linked"]),
        (
            &["linked", "second", "other"],
            "shell",
            &["linked", "second"],
        ),
        (&["shell", "linked", "other"], "missing", &[]),
    ] {
        let names: Vec<_> = listed.iter().map(OsString::from).collect();
        assert_eq!(
            hidden_names(&directory, &names, OsStr::new(shown)).unwrap(),
            hidden,
            "{shown} in {listed:?}"
        );
    }
}

/// The name of a tool can be longer than a filesystem permits for a file.
#[test]
#[test_r::timeout("30s")]
async fn a_tool_with_the_longest_name_has_private_directories() {
    let name = "a".repeat(256);
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("tmp/other", "agent");
    let tool = sandbox.invocation_of(&name, true);
    let file = format!("tmp/{name}/file");
    tool.write(&file, "private").await.unwrap();
    assert_eq!(tool.read(&file).await.unwrap(), "private");
    assert_eq!(tool.list("tmp").await, [format!("{name}/"), "other".into()]);
    assert_eq!(tool.list(&format!("etc/{name}")).await, [""; 0]);
    assert_eq!(sandbox.invocations_on_disk(), 1);
    sandbox
        .filesystem
        .remove_private_directories(Arc::clone(&tool.view))
        .await
        .unwrap();
    assert_eq!(sandbox.invocations_on_disk(), 0);
}

#[test]
#[test_r::timeout("30s")]
async fn the_directories_of_the_view_cannot_be_removed_or_replaced() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_makes_directory("tmp");
    sandbox.agent_writes("file", "agent");
    sandbox.agent_makes_directory("empty");
    let tool = sandbox.tool();
    for path in ["tmp", "etc", "tmp/shell", "etc/shell", "mnt/shell"] {
        let busy = Some(ViewRefusal::Busy);
        assert_eq!(refusal(tool.rename(path, "moved").await), busy, "{path}");
        assert_eq!(refusal(tool.rename("empty", path).await), busy, "{path}");
        assert_eq!(
            refusal(sandbox.filesystem.remove_directory(tool.at(path)).await),
            busy,
            "{path}"
        );
    }
    tool.rename("empty", "moved").await.unwrap();
    sandbox
        .filesystem
        .remove_directory(tool.at("moved"))
        .await
        .unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn no_name_crosses_the_boundary_of_a_private_directory() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("workspace/file", "agent");
    let tool = sandbox.tool();
    tool.write("tmp/shell/file", "private").await.unwrap();
    for (from, to) in [
        ("workspace/file", "tmp/shell/new"),
        ("tmp/shell/file", "workspace/new"),
        ("tmp/shell/file", "tmp/new"),
        ("tmp/shell/file", "etc/new"),
    ] {
        let crosses = ErrorKind::CrossesDevices;
        assert_eq!(failure(tool.rename(from, to).await), crosses, "{from}");
        assert_eq!(failure(tool.hard_link(from, to).await), crosses, "{from}");
    }
    assert_eq!(
        failure(tool.rename("workspace/missing", "etc/new").await),
        ErrorKind::NotFound
    );
    for parent in ["tmp", "etc"] {
        assert!(
            !sandbox.agent_path(parent).exists(),
            "a refused operation creates nothing"
        );
    }
    tool.make_directory("tmp/shell/below").await.unwrap();
    tool.hard_link("tmp/shell/file", "tmp/shell/linked")
        .await
        .unwrap();
    tool.rename("tmp/shell/linked", "tmp/shell/below/moved")
        .await
        .unwrap();
    assert_eq!(tool.read("tmp/shell/below/moved").await.unwrap(), "private");
    tool.rename("workspace/file", "workspace/moved")
        .await
        .unwrap();
    assert_eq!(sandbox.agent_reads("workspace/moved"), "agent");
}

#[test]
#[test_r::timeout("30s")]
async fn config_and_volumes_are_read_only() {
    let sandbox = Sandbox::new().await;
    let tool = sandbox.tool();
    let read_only = Some(ViewRefusal::ReadOnly);
    for private in ["etc/shell", "mnt/shell"] {
        let new = format!("{private}/new");
        assert_eq!(refusal(tool.write(&new, "x").await), read_only);
        assert_eq!(refusal(tool.make_directory(&new).await), read_only);
        let link = sandbox
            .filesystem
            .create_symlink(tool.at(&new), SandboxSymlinkTarget("x".into()))
            .await;
        assert_eq!(refusal(link), read_only);
        assert_eq!(
            refusal(sandbox.filesystem.unlink_file(tool.at(&new)).await),
            read_only
        );
        let resolved = sandbox
            .filesystem
            .resolve_path_target(tool.at(private))
            .await
            .unwrap();
        assert!(resolved.lies_in_read_only_view());
        let opened = SandboxHandle::Directory(tool.directory(private).await.unwrap());
        assert!(opened.lies_in_read_only_view() && !opened.lies_in_scratch());
        assert_eq!(tool.list(private).await, Vec::<String>::new());
    }
    let scratch = SandboxHandle::Directory(tool.directory("tmp/shell").await.unwrap());
    assert!(scratch.lies_in_scratch() && !scratch.lies_in_read_only_view());
    let agent = SandboxHandle::Directory(tool.directory("tmp").await.unwrap());
    assert!(!agent.lies_in_scratch() && !agent.lies_in_read_only_view());
}

#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn a_confined_path_must_stay_in_scratch() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("workspace/secret", "agent");
    sandbox.agent_makes_directory("tmp");
    let tool = sandbox.tool();
    tool.write("tmp/shell/file", "private").await.unwrap();
    for (link, target) in [
        ("tmp/shell/to-secret", "../../workspace/secret"),
        ("tmp/shell/to-new", "../../workspace/new"),
        ("tmp/shell/to-file", "file"),
    ] {
        sandbox
            .filesystem
            .create_symlink(tool.at(link), SandboxSymlinkTarget(target.into()))
            .await
            .unwrap();
    }
    let confined = |path: &str| tool.at(path).confined_to_scratch();
    let leaves = Some(ViewRefusal::LeavesScratch);

    for path in ["tmp/shell/file", "tmp/shell/to-file"] {
        assert_eq!(tool.read_at(confined(path)).await.unwrap(), "private");
    }
    assert_eq!(
        refusal(tool.read_at(confined("tmp/shell/to-secret")).await),
        leaves
    );
    assert_eq!(
        refusal(tool.write_at(confined("tmp/shell/to-new"), "x").await),
        leaves
    );
    assert!(!sandbox.agent_path("workspace/new").exists());
    // Without the confinement, the tool can follow its own link.
    assert_eq!(tool.read("tmp/shell/to-secret").await.unwrap(), "agent");

    // A descriptor in scratch is a confined start, and `..` leaves it nowhere.
    let scratch = tool.directory("tmp/shell").await.unwrap();
    let from_scratch = |path: &str| SandboxPath::at(scratch.clone(), path).confined_to_scratch();
    assert_eq!(tool.read_at(from_scratch("file")).await.unwrap(), "private");

    // The agent moves its `/tmp`, so the descriptor no longer names the parent of the scratch.
    let parent = tool.directory("tmp").await.unwrap();
    let from_parent = || SandboxPath::at(parent.clone(), "shell/file");
    assert_eq!(
        tool.read_at(from_parent().confined_to_scratch())
            .await
            .unwrap(),
        "private"
    );
    sandbox.agent_moves("tmp", "old");
    sandbox.agent_writes("old/shell/file", "agent");
    assert_eq!(
        refusal(tool.read_at(from_parent().confined_to_scratch()).await),
        leaves
    );
    // The operations that change something resolve their path first.
    let resolution = sandbox
        .filesystem
        .resolve_path_target(from_parent().confined_to_scratch())
        .await;
    assert_eq!(refusal(resolution), leaves);
    assert_eq!(tool.read_at(from_parent()).await.unwrap(), "agent");
    assert_eq!(tool.read("tmp/shell/file").await.unwrap(), "private");
}

#[test]
#[test_r::timeout("30s")]
async fn a_view_without_the_files_of_the_agent_has_only_the_private_directories() {
    let sandbox = Sandbox::new().await;
    sandbox.agent_writes("workspace/secret", "agent");
    sandbox.agent_writes("tmp/file", "agent");
    let tool = sandbox.invocation(false);
    let read_only = Some(ViewRefusal::ReadOnly);
    assert_eq!(tool.list(".").await, ["etc/", "mnt/", "tmp/"]);
    assert_eq!(tool.list("tmp").await, ["shell/"]);
    assert_eq!(sandbox.invocations_on_disk(), 0);
    for path in ["workspace/secret", "tmp/file"] {
        assert_eq!(
            failure(tool.read(path).await),
            ErrorKind::NotFound,
            "{path}"
        );
    }
    for path in ["new", "tmp/new", "etc/shell/new"] {
        assert_eq!(refusal(tool.write(path, "x").await), read_only, "{path}");
    }
    tool.write("tmp/shell/file", "private").await.unwrap();
    assert_eq!(tool.read("tmp/shell/file").await.unwrap(), "private");
    assert!(!sandbox.agent_path("new").exists());
    assert!(!sandbox.agent_path("tmp/new").exists());
}

#[test]
#[test_r::timeout("30s")]
async fn directories_of_the_view_keep_their_identity_when_they_get_on_disk() {
    let sandbox = Sandbox::new().await;
    let tool = sandbox.tool();
    let open = async |path: &str| SandboxHandle::Directory(tool.directory(path).await.unwrap());
    let same = async |left: &SandboxHandle, right: &SandboxHandle| {
        sandbox
            .filesystem
            .is_same_open_object(left.clone(), right.clone())
            .await
            .unwrap()
    };
    let stand_in = open("tmp").await;
    assert!(same(&stand_in, &open("tmp").await).await);
    assert!(!same(&stand_in, &open("etc").await).await);
    sandbox
        .filesystem
        .flush(&stand_in, SandboxFlushLevel::DataAndMetadata)
        .await
        .unwrap();

    let key = async || {
        sandbox
            .filesystem
            .resolve_path_target(tool.at("tmp/shell/file"))
            .await
            .unwrap()
            .name_comparison_key()
    };
    let key_of = async |path: SandboxPath| {
        let resolved = sandbox.filesystem.resolve_path_target(path).await;
        resolved.unwrap().name_comparison_key()
    };
    // The agent creates its `/tmp` and a file in it while the tool creates that file.
    assert!(key_of(tool.at("tmp/file")).await == key_of(SandboxPath::at_root("tmp")).await);
    let before = key().await;
    tool.write("tmp/shell/file", "private").await.unwrap();
    assert!(before == key().await);

    sandbox.agent_makes_directory("tmp");
    let real = open("tmp").await;
    assert!(!same(&stand_in, &real).await);
    assert!(same(&real, &open("tmp/shell/..").await).await);
}

#[test]
#[test_r::timeout("30s")]
async fn times_change_through_a_descriptor_and_a_path_in_scratch() {
    let sandbox = Sandbox::new().await;
    let tool = sandbox.tool();
    tool.write("tmp/shell/file", "private").await.unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    let changes = SandboxTimeChanges {
        accessed: SandboxTimeChange::Keep,
        modified: SandboxTimeChange::Set(time),
    };
    sandbox
        .filesystem
        .set_path_times(tool.at("tmp/shell/file"), SandboxFollow::Yes, changes)
        .await
        .unwrap();
    let directory = SandboxHandle::Directory(tool.directory("tmp/shell").await.unwrap());
    sandbox
        .filesystem
        .set_handle_times(directory.clone(), changes)
        .await
        .unwrap();
    sandbox
        .filesystem
        .flush(&directory, SandboxFlushLevel::DataAndMetadata)
        .await
        .unwrap();
    for path in ["tmp/shell/file", "tmp/shell"] {
        let attributes = sandbox
            .filesystem
            .get_path_attributes(tool.at(path), SandboxFollow::No)
            .await
            .unwrap();
        assert_eq!(attributes.modified, Some(time), "{path}");
    }
}
