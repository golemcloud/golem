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

//! The view that one tool invocation has of a sandbox.
//!
//! The invocation sees the files of the agent, except at `/tmp/<tool>`, `/etc/<tool>` and
//! `/mnt/<tool>`: there it sees its own private directories, as if they were mounted. The files
//! that the agent has at those paths stay on disk and no path of the invocation reaches them.
//!
//! The kernel has no such mounts, so each path operation walks its path here, one component at a
//! time, and changes over to a private directory where a mount would be. The operation then runs
//! on the final name in the directory that the walk pinned.

use super::super::SandboxFollow;
use super::super::name_comparison::NativeNameComparisonMode;
use super::super::object_identity::{
    NativeFileIdentity, SandboxDirectoryId, directory_identity, native_file_identity,
};
use super::path_resolution::native_name_comparison_mode;
use super::{NativeNameModeProbe, NativeNameModeSource, NativeRootHandles, admit_root};
use cap_fs_ext::DirExt as _;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt::{Debug, Display, Formatter};
use std::io::{Error, ErrorKind, Result};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// How many symlinks one walk follows, as on Linux.
const MAX_SYMLINKS: usize = 40;

/// How many steps one walk takes. The symlinks of the agent can lead a walk through `/tmp` again
/// and again, and the limit of the symlinks bounds only how deep such a walk gets.
const MAX_STEPS: usize = 4096;

/// How often one walk looks up a name again that another invocation replaced meanwhile.
const MAX_LOOKUPS_OF_ONE_NAME: usize = 16;

/// The directory of a sandbox that holds the private directories of its running tools.
const INVOCATIONS_DIRECTORY: &str = "invocations";

/// One of the directories that a tool invocation has for itself.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum PrivateDirectory {
    /// `/tmp/<tool>`: scratch space, which the tool can change.
    Scratch,
    /// `/etc/<tool>`: read-only.
    Config,
    /// `/mnt/<tool>`: read-only.
    Volumes,
}

impl PrivateDirectory {
    /// The order decides when the agent has one directory at two of the parent paths.
    const ALL: [Self; 3] = [Self::Scratch, Self::Config, Self::Volumes];

    fn parent_name(self) -> &'static str {
        match self {
            Self::Scratch => "tmp",
            Self::Config => "etc",
            Self::Volumes => "mnt",
        }
    }

    pub(in crate::filesystem::sandbox) fn is_read_only(self) -> bool {
        self != Self::Scratch
    }
}

/// Why a tool view refuses an operation. A refusal changes nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ViewRefusal {
    /// The operation changes a read-only part of the view.
    ReadOnly,
    /// The operation removes or replaces a directory that the view needs.
    Busy,
    /// A path that needs no permission left the scratch directory.
    LeavesScratch,
}

impl Display for ViewRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ReadOnly => "the path is read-only for the tool",
            Self::Busy => "the directory holds a private directory of the tool",
            Self::LeavesScratch => "the path leaves the scratch directory of the tool",
        })
    }
}

impl std::error::Error for ViewRefusal {}

impl From<ViewRefusal> for Error {
    fn from(refusal: ViewRefusal) -> Self {
        let kind = match refusal {
            ViewRefusal::ReadOnly => ErrorKind::ReadOnlyFilesystem,
            ViewRefusal::Busy => ErrorKind::ResourceBusy,
            ViewRefusal::LeavesScratch => ErrorKind::PermissionDenied,
        };
        Self::new(kind, refusal)
    }
}

/// The view of one tool invocation. All directories that the invocation opens share it.
pub(crate) struct ToolView {
    /// Tells the views of this process apart. It is also the name of the directory of the
    /// invocation in [`INVOCATIONS_DIRECTORY`], so no two invocations share one.
    serial: u64,
    /// The name of the tool, which is the name of its private directories.
    tool: Box<OsStr>,
    /// Whether the invocation sees the files of the agent.
    sees_agent_files: bool,
    root: Arc<Mutex<Option<NativeRootHandles>>>,
    /// Whether an ordered file effect of the invocation started.
    ran_effect: AtomicBool,
    private: Mutex<PrivateState>,
    name_mode_source: NativeNameModeSource,
    name_mode_probe: NativeNameModeProbe,
}

/// What can be on disk of the private directories. The view keeps no handle of them: an open
/// handle would keep the space of the sandbox in use after its deletion.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum PrivateState {
    #[default]
    Absent,
    /// A creation started and did not end, so a part of the directories can be there.
    Started,
    Created,
}

/// Where a directory lies in the view.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(in crate::filesystem::sandbox) enum Place {
    /// The root of the view.
    Root,
    /// The directory that `/tmp`, `/etc` or `/mnt` names.
    Parent(PrivateDirectory),
    /// Any other directory of the agent.
    Agent,
    /// A private directory.
    Private(PrivateDirectory),
    /// A directory below a private directory.
    BelowPrivate(PrivateDirectory),
}

impl Place {
    /// The place of a directory that is an entry on disk of a directory at this place.
    fn below(self) -> Self {
        match self {
            Self::Private(private) | Self::BelowPrivate(private) => Self::BelowPrivate(private),
            Self::Root | Self::Parent(_) | Self::Agent => Self::Agent,
        }
    }
}

/// A directory of a view.
#[derive(Clone)]
pub(in crate::filesystem::sandbox) struct ViewDirectory {
    pub(in crate::filesystem::sandbox) view: Arc<ToolView>,
    pub(in crate::filesystem::sandbox) place: Place,
    /// `None` when the directory is not on disk: the root of a view without the files of the
    /// agent, a parent that the agent does not have, and a private directory before its creation.
    pub(in crate::filesystem::sandbox) directory: Option<Arc<cap_std::fs::Dir>>,
}

/// What an operation does with the entry at its path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::filesystem::sandbox) enum Intent {
    /// Reads attributes. Such an operation has no place in the recorded order of the file
    /// effects, so it creates nothing.
    Inspect,
    /// Reads anything else.
    Read,
    /// Changes the object at the entry.
    Modify,
    /// Creates the entry, or changes the object at it.
    Create,
    /// Removes the entry.
    Remove,
    /// Creates the entry, or puts another object there.
    Replace,
}

impl Intent {
    fn changes(self) -> bool {
        !matches!(self, Self::Inspect | Self::Read)
    }

    fn creates(self) -> bool {
        matches!(self, Self::Create | Self::Replace)
    }

    fn removes(self) -> bool {
        matches!(self, Self::Remove | Self::Replace)
    }
}

/// The final entry of a walked path.
pub(in crate::filesystem::sandbox) enum FinalEntry {
    /// A directory that the walk entered: one that the view puts at the name, or one that the
    /// path names with `.` or `..`.
    Directory(ViewDirectory),
    /// The entry in the parent. It can be missing.
    Name,
}

/// A walked path: the directory that the walk pinned, and the final entry in it.
pub(in crate::filesystem::sandbox) struct Walked {
    pub(in crate::filesystem::sandbox) parent: ViewDirectory,
    /// The name of the entry in `parent`; `.` for `parent` itself.
    pub(in crate::filesystem::sandbox) name: OsString,
    pub(in crate::filesystem::sandbox) entry: FinalEntry,
}

/// What a name in a directory of a view is.
enum Child {
    Private(PrivateDirectory),
    Parent(PrivateDirectory),
    Symlink,
    Directory,
    Other,
    Missing,
}

impl Walked {
    /// Whether the walk entered the directory at the path.
    pub(in crate::filesystem::sandbox) fn is_directory_of_view(&self) -> bool {
        matches!(self.entry, FinalEntry::Directory(_))
    }

    /// The directory and the name in it on which an operation runs. The name is not a symlink
    /// that the operation has to follow.
    ///
    /// When the agent has no directory at the place of the parent, an `intent` that creates an
    /// entry creates it, and any other fails. Call this after every check that can refuse the
    /// operation, because a refusal changes nothing.
    pub(in crate::filesystem::sandbox) fn on_disk(
        &self,
        intent: Intent,
    ) -> Result<(Arc<cap_std::fs::Dir>, PathBuf)> {
        if matches!(self.entry, FinalEntry::Name)
            && self.parent.directory.is_none()
            && self.parent.view.sees_agent_files
            && intent.creates()
        {
            return Ok((create_parent(&self.parent)?, self.name.clone().into()));
        }
        let (directory, name) = match &self.entry {
            FinalEntry::Directory(directory) => (directory, OsStr::new(".")),
            FinalEntry::Name => (&self.parent, self.name.as_os_str()),
        };
        let directory = directory.directory.clone().ok_or(match &self.entry {
            FinalEntry::Directory(_) => ErrorKind::InvalidInput,
            FinalEntry::Name => ErrorKind::NotFound,
        })?;
        Ok((directory, name.into()))
    }

    /// The private directory that the operation reads or changes.
    pub(in crate::filesystem::sandbox) fn private(&self) -> Option<PrivateDirectory> {
        self.target_directory().private()
    }

    /// The directory at the path, or else the directory that holds the entry at the path.
    fn target_directory(&self) -> &ViewDirectory {
        match &self.entry {
            FinalEntry::Directory(directory) => directory,
            FinalEntry::Name => &self.parent,
        }
    }
}

enum Step {
    Up,
    Name(OsString),
}

impl Debug for ToolView {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolView")
            .field("tool", &self.tool)
            .field("serial", &self.serial)
            .finish_non_exhaustive()
    }
}

impl ToolView {
    pub(super) fn new(
        root: Arc<Mutex<Option<NativeRootHandles>>>,
        tool: &str,
        sees_agent_files: bool,
        name_mode_source: NativeNameModeSource,
        name_mode_probe: NativeNameModeProbe,
    ) -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        Self {
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
            tool: OsString::from(tool).into_boxed_os_str(),
            sees_agent_files,
            root,
            ran_effect: AtomicBool::new(false),
            private: Mutex::default(),
            name_mode_source,
            name_mode_probe,
        }
    }

    /// The view of a tool on an adapter without native storage.
    #[cfg(test)]
    pub(crate) fn without_storage(tool: &str, sees_agent_files: bool) -> Self {
        Self::new(
            Arc::default(),
            tool,
            sees_agent_files,
            NativeNameModeSource::NativeDetection,
            NativeNameModeProbe::default(),
        )
    }

    /// Tells the views of this process apart.
    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// Records that an ordered file effect of the invocation starts. Only such an effect creates
    /// the private directories.
    pub(crate) fn record_effect(&self) {
        self.ran_effect.store(true, Ordering::Release);
    }

    /// Whether an ordered file effect of the invocation started, so that the private directories
    /// can be on disk.
    pub(crate) fn ran_effect(&self) -> bool {
        self.ran_effect.load(Ordering::Acquire)
    }

    /// The variables that tell the tool its writable and its read-only private directory.
    pub(crate) fn environment(&self) -> [(&'static str, String); 3] {
        let path = |directory: PrivateDirectory| {
            format!("/{}/{}/", directory.parent_name(), self.tool.display())
        };
        [
            ("TMPDIR", path(PrivateDirectory::Scratch)),
            ("TOOL_TMP", path(PrivateDirectory::Scratch)),
            ("TOOL_CONFIG", path(PrivateDirectory::Config)),
        ]
    }

    /// Whether the absolute `path`, which has no `.` and `..`, names the scratch directory of the
    /// invocation or something below it.
    pub(crate) fn is_scratch_path(&self, path: &str) -> bool {
        let scratch = Path::new("/")
            .join(PrivateDirectory::Scratch.parent_name())
            .join(&*self.tool);
        Path::new(path).starts_with(scratch)
    }

    pub(in crate::filesystem::sandbox) fn root_directory(
        self: &Arc<Self>,
    ) -> Result<ViewDirectory> {
        Ok(ViewDirectory {
            view: Arc::clone(self),
            place: Place::Root,
            directory: self
                .sees_agent_files
                .then(|| self.agent_root())
                .transpose()?,
        })
    }

    fn agent_root(&self) -> Result<Arc<cap_std::fs::Dir>> {
        Ok(admit_root(&self.root)?.directory())
    }

    /// The path of a private directory in the root of the sandbox. It does not hold the name of the
    /// tool, which can be longer than the filesystem permits for a name.
    fn private_path(&self, private: PrivateDirectory) -> PathBuf {
        [
            OsStr::new(INVOCATIONS_DIRECTORY),
            OsStr::new(&self.serial.to_string()),
            OsStr::new(private.parent_name()),
        ]
        .iter()
        .collect()
    }

    /// The private directory. Creates it first, unless `intent` creates nothing.
    fn enter_private(
        self: &Arc<Self>,
        private: PrivateDirectory,
        intent: Intent,
    ) -> Result<ViewDirectory> {
        let mut state = self.private.lock().expect("tool view lock poisoned");
        if intent != Intent::Inspect && *state != PrivateState::Created {
            self.create_private_directories(&mut state)?;
        }
        let directory = (*state == PrivateState::Created)
            .then(|| {
                let container = admit_root(&self.root)?.container;
                container.open_dir(self.private_path(private)).map(Arc::new)
            })
            .transpose()?;
        Ok(ViewDirectory {
            view: Arc::clone(self),
            place: Place::Private(private),
            directory,
        })
    }

    /// Finds the directory at `/tmp`, `/etc` or `/mnt`.
    fn find_parent(self: &Arc<Self>, private: PrivateDirectory) -> Result<FoundParent> {
        let mut walk = Walk {
            passed: Some(Vec::new()),
            ..Walk::new(self.root_directory()?, Intent::Inspect, false)
        };
        walk.enter_parent(private)?;
        Ok(FoundParent {
            directory: walk.current().clone(),
            passed: walk.passed.unwrap_or_default(),
        })
    }

    /// Creates the private directories, on the first use.
    fn create_private_directories(&self, state: &mut PrivateState) -> Result<()> {
        let container = admit_root(&self.root)?.container;
        *state = PrivateState::Started;
        for private in PrivateDirectory::ALL {
            container.create_dir_all(self.private_path(private))?;
        }
        *state = PrivateState::Created;
        Ok(())
    }

    /// Removes the private directories with everything in them.
    pub(super) fn remove_private_directories(&self) -> Result<()> {
        let mut state = self.private.lock().expect("tool view lock poisoned");
        if *state == PrivateState::Absent {
            return Ok(());
        }
        *state = PrivateState::Started;
        let container = admit_root(&self.root)?.container;
        match container
            .remove_dir_all(Path::new(INVOCATIONS_DIRECTORY).join(self.serial.to_string()))
        {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        *state = PrivateState::Absent;
        Ok(())
    }

    /// Whether `name` and the name `shown` of a directory of the view name one entry of
    /// `directory`, which is `None` for a parent that the agent does not have.
    fn is_same_entry(
        self: &Arc<Self>,
        directory: Option<&cap_std::fs::Dir>,
        name: &OsStr,
        shown: &OsStr,
    ) -> Result<bool> {
        if name == shown {
            return Ok(true);
        }
        let folds_equal = folds_equal(name, shown);
        if let Some(directory) = directory {
            match entry_identity(directory, shown)? {
                // A directory has one name, so another spelling that finds it is an alias, for
                // example a short name of Windows. A file can also have hard links.
                Some((entry, is_directory)) => {
                    let finds_entry =
                        entry_identity(directory, name)?.is_some_and(|(found, _)| found == entry);
                    return Ok(finds_entry
                        && (is_directory
                            || !self.are_hard_links(directory, &entry, name, shown)?));
                }
                None if !folds_equal || entry_identity(directory, name)?.is_some() => {
                    return Ok(false);
                }
                None => {}
            }
        }
        if !folds_equal || !self.sees_agent_files {
            return Ok(false);
        }
        // Neither entry is there, so the directory itself has to tell. A directory that the agent
        // does not have would get the mode of the root.
        let root = self.agent_root()?;
        Ok(!self.compares_names_exactly(directory.unwrap_or(&root))?)
    }

    fn compares_names_exactly(&self, directory: &cap_std::fs::Dir) -> Result<bool> {
        let directory = operations::reopened(directory)?;
        Ok(native_name_comparison_mode(
            &directory,
            &directory_identity(&directory)?,
            self.name_mode_source,
            &self.name_mode_probe,
        )? == NativeNameComparisonMode::Exact)
    }

    /// Whether `left` and `right`, which differ and both find `file` in `directory`, are two
    /// entries of it.
    fn are_hard_links(
        &self,
        directory: &cap_std::fs::Dir,
        file: &NativeFileIdentity,
        left: &OsStr,
        right: &OsStr,
    ) -> Result<bool> {
        // Only a validated XFS volume proves that an entry has no other names. Elsewhere, the
        // listing has to tell.
        #[cfg(target_os = "linux")]
        if matches!(self.name_mode_source, NativeNameModeSource::ValidatedXfs(_))
            && self.compares_names_exactly(directory)?
        {
            return Ok(true);
        }
        let mut names = Vec::new();
        for entry in directory.entries()? {
            names.push(entry?.file_name());
        }
        let links = names_of(directory, &names, file)?;
        Ok(find_two_entries(&links, left, right))
    }
}

/// Where the view finds the directory at `/tmp`, `/etc` or `/mnt`.
struct FoundParent {
    directory: ViewDirectory,
    /// The directories and symlinks on the way.
    passed: Vec<NativeFileIdentity>,
}

/// Whether a filesystem that ignores case can take the names for one. The case folds of some
/// letters outside ASCII are ASCII letters, which a change to upper case finds.
fn folds_equal(left: &OsStr, right: &OsStr) -> bool {
    let folded = |name: &OsStr| name.to_string_lossy().to_uppercase().to_lowercase();
    folded(left) == folded(right)
}

/// The names of `listed`, the names in a listing of `directory`, that find `object`.
fn names_of(
    directory: &cap_std::fs::Dir,
    listed: &[OsString],
    object: &NativeFileIdentity,
) -> Result<Vec<OsString>> {
    let mut names = Vec::new();
    for name in listed {
        if entry_identity(directory, name)?.is_some_and(|(found, _)| found == *object) {
            names.push(name.clone());
        }
    }
    Ok(names)
}

/// The names of `listed`, the names in a listing of `directory`, that a directory of the view with
/// the name `shown` hides. When the listing does not tell which entry `shown` finds, these are all
/// names of the object.
fn hidden_names(
    directory: &cap_std::fs::Dir,
    listed: &[OsString],
    shown: &OsStr,
) -> Result<Vec<OsString>> {
    if listed.iter().any(|name| name == shown) {
        return Ok(vec![shown.to_os_string()]);
    }
    let Some((object, _)) = entry_identity(directory, shown)? else {
        return Ok(Vec::new());
    };
    let names = names_of(directory, listed, &object)?;
    Ok(match entry_found_by(&names, shown) {
        Some(name) => vec![name.clone()],
        None => names,
    })
}

/// Whether both names find one object in `directory`.
fn find_one_object(
    directory: Option<&cap_std::fs::Dir>,
    left: &OsStr,
    right: &OsStr,
) -> Result<bool> {
    let Some(directory) = directory else {
        return Ok(false);
    };
    let Some((object, _)) = entry_identity(directory, right)? else {
        return Ok(false);
    };
    Ok(entry_identity(directory, left)?.is_some_and(|(found, _)| found == object))
}

/// Whether `left` and `right` find two of `links`, the entries of one file in a listing. A listing
/// gives each entry once and gives no aliases. When it does not tell which entry a name finds, the
/// names count as one, so that the view hides too much and not too little.
fn find_two_entries(links: &[OsString], left: &OsStr, right: &OsStr) -> bool {
    match (entry_found_by(links, left), entry_found_by(links, right)) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    }
}

/// The one of `links`, the entries of one file, that `name` finds, or `None` when that is unknown.
fn entry_found_by<'a>(links: &'a [OsString], name: &OsStr) -> Option<&'a OsString> {
    let only = |mut found: Vec<&'a OsString>| (found.len() == 1).then(|| found.remove(0));
    links.iter().find(|link| *link == name).or_else(|| {
        let folded: Vec<_> = links
            .iter()
            .filter(|link| folds_equal(link, name))
            .collect();
        only(if folded.is_empty() {
            links.iter().collect()
        } else {
            folded
        })
    })
}

/// The object at `name`, and whether it is a directory. No entry has a name that is longer than the
/// filesystem permits.
fn entry_identity(
    directory: &cap_std::fs::Dir,
    name: &OsStr,
) -> Result<Option<(NativeFileIdentity, bool)>> {
    match directory.symlink_metadata(name) {
        Ok(metadata) => Ok(Some((native_file_identity(&metadata)?, metadata.is_dir()))),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::InvalidFilename
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

impl ViewDirectory {
    fn beside(&self, place: Place, directory: Option<Arc<cap_std::fs::Dir>>) -> Self {
        Self {
            view: Arc::clone(&self.view),
            place,
            directory,
        }
    }

    pub(in crate::filesystem::sandbox) fn identity(&self) -> Result<SandboxDirectoryId> {
        match (&self.directory, self.place) {
            (
                Some(directory),
                Place::Root | Place::Parent(_) | Place::Agent | Place::BelowPrivate(_),
            ) => directory_identity(directory),
            // The identity of a private directory does not change when it gets created.
            (Some(_), Place::Private(_)) | (None, _) => {
                Ok(SandboxDirectoryId(NativeFileIdentity::View {
                    view: self.view.serial,
                    place: self.place,
                }))
            }
        }
    }

    /// The private directory that this directory lies in.
    pub(in crate::filesystem::sandbox) fn private(&self) -> Option<PrivateDirectory> {
        match self.place {
            Place::Private(private) | Place::BelowPrivate(private) => Some(private),
            Place::Root | Place::Parent(_) | Place::Agent => None,
        }
    }

    /// Whether the view does not permit a change of the directory and of its entries.
    pub(in crate::filesystem::sandbox) fn is_read_only(&self) -> bool {
        match self.private() {
            Some(private) => private.is_read_only(),
            None => !self.view.sees_agent_files,
        }
    }

    /// The private directory that this directory holds under the name of the tool.
    fn holds(&self) -> Result<Option<PrivateDirectory>> {
        match (self.place, &self.directory) {
            (Place::Parent(private), _) => Ok(Some(private)),
            (Place::Root | Place::Agent, Some(directory)) => {
                // The agent can have one directory at `/tmp` and at another path, for example
                // through a symlink. A mount shows at each of them.
                let identity = directory_identity(directory)?;
                let root = self.view.agent_root()?;
                for private in PrivateDirectory::ALL {
                    match root.open_dir(private.parent_name()) {
                        Ok(parent) if directory_identity(&parent)? == identity => {
                            return Ok(Some(private));
                        }
                        Err(error) if !is_absent(&error) => return Err(error),
                        _ => {}
                    }
                }
                Ok(None)
            }
            (Place::Root | Place::Agent, None)
            | (Place::Private(_) | Place::BelowPrivate(_), _) => Ok(None),
        }
    }

    fn child(&self, name: &OsStr) -> Result<Child> {
        let view = &self.view;
        let directory = self.directory.as_deref();
        // The cheapest check is first. The last one can list the directory, so it runs only for a
        // directory that holds a private directory.
        if self.private().is_none()
            && (matches!(self.place, Place::Parent(_))
                || folds_equal(name, &view.tool)
                || find_one_object(directory, name, &view.tool)?)
            && let Some(private) = self.holds()?
            && view.is_same_entry(directory, name, &view.tool)?
        {
            return Ok(Child::Private(private));
        }
        if self.place == Place::Root {
            for private in PrivateDirectory::ALL {
                let parent = OsStr::new(private.parent_name());
                if folds_equal(name, parent) && view.is_same_entry(directory, name, parent)? {
                    return Ok(Child::Parent(private));
                }
            }
        }
        let Some(directory) = directory else {
            return Ok(Child::Missing);
        };
        match directory.symlink_metadata(name) {
            Ok(metadata) if metadata.is_symlink() => Ok(Child::Symlink),
            Ok(metadata) if metadata.is_dir() => Ok(Child::Directory),
            Ok(_) => Ok(Child::Other),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Child::Missing),
            Err(error) => Err(error),
        }
    }

    /// The entries that the view shows in this directory: the name, and the type of an entry on
    /// disk or `None` for a directory of the view.
    pub(in crate::filesystem::sandbox) fn entries(
        &self,
    ) -> Result<Vec<(OsString, Option<cap_std::fs::FileType>)>> {
        let mut shown = Vec::new();
        if self.holds()?.is_some() {
            shown.push(self.view.tool.to_os_string());
        }
        if self.place == Place::Root {
            shown.extend(PrivateDirectory::ALL.map(|private| private.parent_name().into()));
        }
        let mut entries = Vec::new();
        if let Some(directory) = &self.directory {
            let listed = directory.entries()?.collect::<Result<Vec<_>>>()?;
            let names: Vec<_> = listed.iter().map(|entry| entry.file_name()).collect();
            let mut hidden = HashSet::new();
            for shown in &shown {
                hidden.extend(hidden_names(directory, &names, shown)?);
            }
            for (entry, name) in listed.iter().zip(names) {
                if !hidden.contains(&name) {
                    entries.push((name, Some(entry.file_type()?)));
                }
            }
        }
        entries.extend(shown.into_iter().map(|name| (name, None)));
        Ok(entries)
    }
}

/// One walk of a path, from a directory of the view.
struct Walk {
    /// The directories from the start to the current one. `..` leaves the last one, and cannot
    /// leave the start.
    stack: Vec<ViewDirectory>,
    symlinks: usize,
    steps: usize,
    intent: Intent,
    /// The directories and symlinks that the walk passed, when its caller needs them.
    passed: Option<Vec<NativeFileIdentity>>,
    /// Whether the path must reach the scratch directory and must not leave it afterwards.
    confined: bool,
    in_scratch: bool,
}

/// Walks `path` from `base`.
///
/// `follow` tells whether a symlink at the end is followed. A path with a separator at the end
/// follows it always. `confined` marks a path that needs no permission: it must end in the
/// scratch directory, also when a symlink or a rename of the agent changes what it names.
pub(in crate::filesystem::sandbox) fn walk(
    base: &ViewDirectory,
    path: &Path,
    follow: SandboxFollow,
    intent: Intent,
    confined: bool,
) -> Result<Walked> {
    let mut walk = Walk::new(refreshed(base, intent)?, intent, confined);
    walk.check_confinement()?;
    let walked = walk.run(path, follow == SandboxFollow::Yes)?;
    if confined && !ends_in_scratch(&walked) {
        return Err(ViewRefusal::LeavesScratch.into());
    }
    if intent.changes() {
        refuse_change(&walked, intent)?;
    }
    Ok(walked)
}

/// The directory as it is now, for one that the tool opened before: a directory that was not on
/// disk can be there now, and the agent can have moved the directory that `/tmp`, `/etc` or
/// `/mnt` named.
pub(in crate::filesystem::sandbox) fn refreshed(
    base: &ViewDirectory,
    intent: Intent,
) -> Result<ViewDirectory> {
    match (base.place, &base.directory) {
        (Place::Private(private), None) => base.view.enter_private(private, intent),
        (Place::Parent(private), opened) if base.view.sees_agent_files => {
            let current = base.view.find_parent(private)?.directory;
            match opened {
                None => Ok(base.beside(base.place, current.directory)),
                Some(_) if current.identity()? == base.identity()? => Ok(base.clone()),
                Some(directory) => Ok(base.beside(Place::Agent, Some(Arc::clone(directory)))),
            }
        }
        _ => Ok(base.clone()),
    }
}

fn ends_in_scratch(walked: &Walked) -> bool {
    walked.private() == Some(PrivateDirectory::Scratch)
}

/// Refuses a change that the view does not permit.
fn refuse_change(walked: &Walked, intent: Intent) -> Result<()> {
    if intent == Intent::Create && walked.is_directory_of_view() {
        // The directory exists, so the operation fails without a change.
        return Ok(());
    }
    if intent.removes() {
        let busy = match &walked.entry {
            FinalEntry::Directory(directory) => walked.name != "." || directory.directory.is_none(),
            FinalEntry::Name => {
                walked.parent.private().is_none() && is_above_private(&walked.parent, &walked.name)?
            }
        };
        if busy {
            return Err(ViewRefusal::Busy.into());
        }
    }
    if walked.target_directory().is_read_only() {
        return Err(ViewRefusal::ReadOnly.into());
    }
    Ok(())
}

/// Whether a private directory would lose its place without the entry `name` of `parent`: the entry
/// is a directory above it, or a symlink that leads to such a directory.
fn is_above_private(parent: &ViewDirectory, name: &OsStr) -> Result<bool> {
    let Some(directory) = &parent.directory else {
        return Ok(false);
    };
    let Some((identity, _)) = entry_identity(directory, name)? else {
        return Ok(false);
    };
    for private in PrivateDirectory::ALL {
        if parent.view.find_parent(private)?.passed.contains(&identity) {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Walk {
    fn new(start: ViewDirectory, intent: Intent, confined: bool) -> Self {
        Self {
            stack: vec![start],
            symlinks: 0,
            steps: 0,
            intent,
            passed: None,
            confined,
            in_scratch: false,
        }
    }

    fn step(&mut self) -> Result<()> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err(ErrorKind::InvalidFilename.into());
        }
        Ok(())
    }

    fn current(&self) -> &ViewDirectory {
        self.stack.last().expect("a walk has a start directory")
    }

    fn check_confinement(&mut self) -> Result<()> {
        if self.confined {
            let in_scratch = self.current().private() == Some(PrivateDirectory::Scratch);
            if self.in_scratch && !in_scratch {
                return Err(ViewRefusal::LeavesScratch.into());
            }
            self.in_scratch = in_scratch;
        }
        Ok(())
    }

    fn push(&mut self, directory: ViewDirectory) -> Result<()> {
        if let (Some(passed), Some(directory)) = (&mut self.passed, &directory.directory) {
            passed.push(directory_identity(directory)?.0);
        }
        self.stack.push(directory);
        self.check_confinement()
    }

    fn up(&mut self) -> Result<()> {
        if self.stack.len() == 1 {
            return Err(escape());
        }
        self.stack.pop();
        self.check_confinement()
    }

    fn run(&mut self, path: &Path, follow: bool) -> Result<Walked> {
        let mut pending = Vec::new();
        push_steps(&mut pending, path)?;
        let names_directory = names_directory(path);
        let mut lookups = 0;
        while let Some(step) = pending.pop() {
            self.step()?;
            let name = match step {
                Step::Up => {
                    self.up()?;
                    continue;
                }
                Step::Name(name) => name,
            };
            let last = pending.is_empty();
            let child = self.current().child(&name)?;
            if last && !(matches!(child, Child::Symlink) && (follow || names_directory)) {
                return self.finish(name, child, names_directory);
            }
            match child {
                Child::Private(private) => {
                    let directory = self.current().view.enter_private(private, self.intent)?;
                    self.push(directory)?;
                }
                Child::Parent(private) => self.enter_parent(private)?,
                Child::Symlink => self.follow(&name, &mut pending)?,
                Child::Directory => {
                    let current = self.current();
                    let directory = current
                        .directory
                        .as_ref()
                        .expect("a directory that is not on disk has no entries on disk")
                        .open_dir_nofollow(&name);
                    match directory {
                        Ok(directory) => {
                            let directory =
                                current.beside(current.place.below(), Some(Arc::new(directory)));
                            self.push(directory)?;
                        }
                        Err(error) => {
                            // Another invocation can replace the directory after its lookup.
                            lookups += 1;
                            if lookups == MAX_LOOKUPS_OF_ONE_NAME
                                || matches!(self.current().child(&name)?, Child::Directory)
                            {
                                return Err(error);
                            }
                            pending.push(Step::Name(name));
                        }
                    }
                }
                Child::Other => return Err(ErrorKind::NotADirectory.into()),
                Child::Missing => return Err(ErrorKind::NotFound.into()),
            }
        }
        let current = self.current().clone();
        Ok(Walked {
            parent: current.clone(),
            name: ".".into(),
            entry: FinalEntry::Directory(current),
        })
    }

    fn finish(&mut self, name: OsString, child: Child, names_directory: bool) -> Result<Walked> {
        if names_directory && matches!(child, Child::Other) {
            return Err(ErrorKind::NotADirectory.into());
        }
        let parent = self.current().clone();
        let entry = match child {
            Child::Private(private) => {
                FinalEntry::Directory(parent.view.enter_private(private, self.intent)?)
            }
            Child::Parent(private) => {
                self.enter_parent(private)?;
                FinalEntry::Directory(self.current().clone())
            }
            Child::Symlink | Child::Directory | Child::Other | Child::Missing => FinalEntry::Name,
        };
        Ok(Walked {
            parent,
            name,
            entry,
        })
    }

    /// Enters the directory that the agent has at `/tmp`, `/etc` or `/mnt`. Without one, the view
    /// shows a directory there that is not on disk.
    fn enter_parent(&mut self, private: PrivateDirectory) -> Result<()> {
        self.step()?;
        let depth = self.stack.len();
        let symlinks = self.symlinks;
        let place = Place::Parent(private);
        // Finding the directory of the agent must not create one on the way.
        let intent = std::mem::replace(&mut self.intent, Intent::Inspect);
        let result = self.enter_agent_parent(private);
        self.intent = intent;
        if let Err(error) = result {
            if !is_absent(&error) {
                return Err(error);
            }
            self.stack.truncate(depth);
        }
        let entered = self.current();
        if self.stack.len() > depth
            && entered.directory.is_some()
            && matches!(entered.place, Place::Agent | Place::Parent(_))
        {
            self.stack
                .last_mut()
                .expect("a walk has a start directory")
                .place = place;
            return Ok(());
        }
        if self.stack.len() == depth
            && entered.place == Place::Root
            && entered.directory.is_some()
            && entered.holds()? == Some(private)
        {
            return Ok(());
        }
        self.stack.truncate(depth);
        self.symlinks = symlinks;
        let stand_in = self.current().beside(place, None);
        self.push(stand_in)
    }

    fn enter_agent_parent(&mut self, private: PrivateDirectory) -> Result<()> {
        let current = self.current();
        let Some(directory) = current.directory.clone() else {
            return Err(ErrorKind::NotFound.into());
        };
        let name = private.parent_name();
        let metadata = directory.symlink_metadata(name)?;
        if !metadata.is_symlink() {
            let parent = current.beside(
                Place::Agent,
                Some(Arc::new(directory.open_dir_nofollow(name)?)),
            );
            return self.push(parent);
        }
        let mut pending = Vec::new();
        self.follow(OsStr::new(name), &mut pending)?;
        let target: PathBuf = pending
            .into_iter()
            .rev()
            .map(|step| match step {
                Step::Up => OsString::from(".."),
                Step::Name(name) => name,
            })
            .collect();
        let walked = self.run(&target.join("."), true)?;
        match walked.entry {
            FinalEntry::Directory(directory) => {
                if walked.name != "." && !matches!(directory.place, Place::Parent(_)) {
                    self.push(directory)?;
                }
                Ok(())
            }
            FinalEntry::Name => {
                let (parent, name) = walked.on_disk(Intent::Inspect)?;
                let entered = Arc::new(parent.open_dir_nofollow(name)?);
                self.push(
                    walked
                        .parent
                        .beside(walked.parent.place.below(), Some(entered)),
                )
            }
        }
    }

    fn follow(&mut self, name: &OsStr, pending: &mut Vec<Step>) -> Result<()> {
        self.symlinks += 1;
        if self.symlinks > MAX_SYMLINKS {
            return Err(too_many_symlinks());
        }
        let directory = self
            .current()
            .directory
            .clone()
            .expect("a directory that is not on disk has no symlinks");
        if let Some(passed) = &mut self.passed
            && let Some((link, _)) = entry_identity(&directory, name)?
        {
            passed.push(link);
        }
        push_steps(pending, &directory.read_link_contents(name)?)
    }
}

/// Creates the directory of the agent that the view showed at the place of `parent`.
fn create_parent(parent: &ViewDirectory) -> Result<Arc<cap_std::fs::Dir>> {
    let Place::Parent(private) = parent.place else {
        return Err(ErrorKind::NotFound.into());
    };
    match parent.view.agent_root()?.create_dir(private.parent_name()) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    // The agent can have something else at the path, which the view hides.
    refreshed(parent, Intent::Inspect)?
        .directory
        .ok_or_else(|| ViewRefusal::ReadOnly.into())
}

/// Whether `error` tells that a path names no directory in the view.
fn is_absent(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
        || error.raw_os_error() == too_many_symlinks().raw_os_error()
        || (error.raw_os_error().is_none() && error.kind() == ErrorKind::PermissionDenied)
}

/// The refusal that cap-std gives for a path that leaves its start directory.
fn escape() -> Error {
    Error::new(
        ErrorKind::PermissionDenied,
        "a path led outside of the filesystem",
    )
}

#[cfg(unix)]
fn too_many_symlinks() -> Error {
    Error::from_raw_os_error(libc::ELOOP)
}

#[cfg(windows)]
fn too_many_symlinks() -> Error {
    Error::from_raw_os_error(windows_sys::Win32::Foundation::ERROR_CANT_RESOLVE_FILENAME as i32)
}

/// Whether `path` can name only a directory, because it ends in a separator or in `.`.
fn names_directory(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let is_separator = |byte: &u8| std::path::is_separator(char::from(*byte));
    match bytes {
        [.., last] if is_separator(last) => true,
        [.., before, b'.'] if is_separator(before) => true,
        _ => false,
    }
}

/// Puts the steps of `path` on `pending`, so that the first one is on top.
fn push_steps(pending: &mut Vec<Step>, path: &Path) -> Result<()> {
    let from = pending.len();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => pending.push(Step::Up),
            Component::Normal(name) => pending.push(Step::Name(name.to_os_string())),
            Component::Prefix(_) | Component::RootDir => {
                pending.truncate(from);
                return Err(escape());
            }
        }
    }
    pending[from..].reverse();
    Ok(())
}

mod operations;
pub(super) use operations::{Opened, open, path_attributes, resolve, set_path_times};

#[cfg(test)]
mod tests;
