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

use super::initial_files::{
    DeclarationView, Declarations, InitialFileSources, PathLookup, PathReader, RetryPreparation,
    declaration_view, declarations_of, directory_entries, holds_initial_file, install, observe,
    sandbox_path, seed_with_retry, validate_compatible,
};
use super::*;
#[cfg(test)]
use crate::filesystem::errors::OperationContext;
use crate::filesystem::host_directories::HostPath;
use futures::{StreamExt as _, TryStreamExt as _};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::time::Duration;

/// The name of the directory that holds the copied tree in a capture directory.
pub(super) const TREE_DIRECTORY: &str = "tree";
/// The name of the file that holds the record in a capture directory.
pub(super) const RECORD_FILE: &str = "record.json";

/// Fills an empty host directory with the contents of a capture directory: `tree/` and the record.
pub(crate) trait RestoreTree: Send {
    /// Fills the empty directory `into`. A failure can leave a part of the contents in `into`.
    fn restore(self, into: &Path) -> impl Future<Output = Result<(), RestoreError>> + Send;

    /// Whether the restored tree holds the modification times of a save. A tree that holds only
    /// the times of an install of initial files gives `false`.
    fn gives_saved_times(&self) -> bool;
}

#[cfg(test)]
impl RestoreTree for std::convert::Infallible {
    async fn restore(self, _into: &Path) -> Result<(), RestoreError> {
        match self {}
    }

    fn gives_saved_times(&self) -> bool {
        match *self {}
    }
}

/// Whether a restore that failed can succeed when it runs again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestoreClass {
    /// The store lost the snapshot: every later attempt gets the same answer.
    Lost,
    /// The restore fails the same way on this executor until something changes.
    Fixed,
    /// The local disk of the executor, or the quota of its volume, is full. The restore fails as
    /// with `Fixed`; only the details of a failed update name the cause.
    DiskFull,
    /// A new attempt can succeed without a change.
    Transient,
}

/// Why a restore did not fill its directory.
#[derive(Debug)]
pub(crate) struct RestoreError {
    /// Whether a new attempt can succeed.
    pub(crate) class: RestoreClass,
    /// The cause of the failure.
    pub(crate) source: anyhow::Error,
}

impl Display for RestoreError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "failed to restore the agent filesystem baseline: {:#}",
            self.source
        )
    }
}

impl std::error::Error for RestoreError {}

/// A restore that gives the tree of a start from the initial files of `files`: each file at its
/// path with the content of its declaration, and the directories on the way to the files.
///
/// A baseline with this restore seeds the files of `files` and then applies the initial-file rule
/// from `files` to the declarations of the start, as an update from `files` does. A start from a
/// manual-update record without a name uses it with the declarations of the source revision, so
/// the start gives what the update gives in a replay. [`InitialFilesRestore::of_read_only`] is
/// the only constructor, so each declaration of `files` is read-only, because only a read-only
/// file comes from the initial-file cache.
pub(crate) struct InitialFilesRestore {
    files: Box<[InitialAgentFile]>,
}

impl InitialFilesRestore {
    /// The restore of `files` when they are all read-only. Only a tree of read-only initial files
    /// gives a record without a name, so `None` comes from a source revision without initial
    /// files, whose start seeds the initial files of the target revision on the empty tree.
    pub(crate) fn of_read_only(files: Box<[InitialAgentFile]>) -> Option<Self> {
        (!files.is_empty()
            && files
                .iter()
                .all(|file| file.permissions == AgentFilePermissions::ReadOnly))
        .then_some(Self { files })
    }
}

impl RestoreTree for InitialFilesRestore {
    async fn restore(self, into: &Path) -> Result<(), RestoreError> {
        let paths = self
            .files
            .iter()
            .map(|file| PathBuf::from(file.path.to_rel_string()).into_boxed_path())
            .collect::<BTreeSet<_>>();
        let tree = into.join(TREE_DIRECTORY);
        let directories = paths
            .iter()
            .flat_map(|path| path.ancestors().skip(1))
            .map(|directory| tree.join(directory))
            .collect::<BTreeSet<PathBuf>>();
        let record = CaptureRecord {
            initial_files: sorted_files(&self.files),
            provisioned_files: Box::new([]),
            left_out: paths.into_iter().collect(),
            link_groups: Box::new([]),
        };
        let bytes = serde_json::to_vec(&record).map_err(|error| RestoreError {
            class: RestoreClass::Fixed,
            source: anyhow::Error::new(error).context("encode the record"),
        })?;
        futures::stream::iter(std::iter::once(tree.clone()).chain(directories))
            .map(Ok)
            .try_for_each(|directory| async move { tokio::fs::create_dir_all(directory).await })
            .await
            .and(tokio::fs::write(into.join(RECORD_FILE), bytes).await)
            .map_err(|error| RestoreError {
                class: RestoreClass::Transient,
                source: anyhow::Error::new(error).context("write the initial files of a restore"),
            })
    }

    /// The restore makes each directory now and leaves out every file, which the baseline then
    /// installs from the initial-file cache, so the tree holds no time of a save.
    fn gives_saved_times(&self) -> bool {
        false
    }
}

/// A copy of the files of an agent filesystem, with its record, in one host directory.
///
/// The directory holds `tree/` and `record.json`. The capture does not depend on the generation
/// that made it. The directory goes away when the capture is discarded or dropped.
pub(crate) struct FilesystemCapture {
    directory: HostDirectory,
}

impl FilesystemCapture {
    /// The host directory that holds `tree/` and `record.json`.
    pub(crate) fn directory(&self) -> &Path {
        self.directory.path().as_path()
    }

    /// Removes the capture directory with all that is in it.
    pub(crate) async fn discard(self) -> Result<(), FilesystemStorageError> {
        self.directory.discard().await.map_err(Into::into)
    }
}

#[cfg(test)]
impl FilesystemCapture {
    /// A capture of an empty directory in `scratch`.
    pub(crate) async fn empty_in(scratch: &HostDirectory) -> Self {
        Self {
            directory: HostDirectory::create_in(
                scratch.path(),
                OsStr::new(&uuid::Uuid::new_v4().to_string()),
            )
            .await
            .expect("the capture directory is made"),
        }
    }
}

/// How a save of a capture can find the files that did not change since the tree of the mark
/// that the capture compared with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ChangeDetection {
    /// Each file whose content changed since the mark has a modification time that the kernel
    /// gave after the mark. So a file with the size and the modification time that it has in the
    /// tree of the mark has the content of that tree.
    SizeMtime,
    /// The save must read each file.
    Full,
}

/// What a capture found.
pub(crate) enum CaptureOutcome {
    /// The tree is the tree of the mark that the caller gave. The capture copied nothing.
    Unchanged,
    /// The tree is what a start from the initial files of the generation gives. The capture
    /// copied nothing. `mark` is the mark of the tree, so a later capture against it gives
    /// [`CaptureOutcome::Unchanged`] until a change.
    InitialFiles { mark: TreeMark },
    /// The capture copied the tree. `mark` is the mark of the copied tree, and `detection` tells
    /// how a save can compare it with the tree of the mark that the caller gave.
    Captured {
        capture: FilesystemCapture,
        mark: TreeMark,
        detection: ChangeDetection,
    },
}

impl CaptureOutcome {
    /// The metric label of the outcome.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::InitialFiles { .. } => "initial_files",
            Self::Captured { .. } => "captured",
        }
    }

    /// The copy of the outcome, when the capture made one.
    fn into_copy(self) -> Option<FilesystemCapture> {
        match self {
            Self::Captured { capture, .. } => Some(capture),
            Self::Unchanged | Self::InitialFiles { .. } => None,
        }
    }
}

/// What a capture that compares with no mark found. It never finds an unchanged tree.
pub(crate) enum WholeCapture {
    /// The tree is what a start from the initial files of the generation gives. The capture
    /// copied nothing.
    InitialFiles,
    /// The capture copied the tree. `mark` is the mark of the copied tree.
    Captured {
        capture: FilesystemCapture,
        mark: TreeMark,
    },
}

impl WholeCapture {
    /// The metric label of the outcome.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::InitialFiles => "initial_files",
            Self::Captured { .. } => "captured",
        }
    }

    /// The copy of the outcome, when the capture made one.
    fn into_copy(self) -> Option<FilesystemCapture> {
        match self {
            Self::Captured { capture, .. } => Some(capture),
            Self::InitialFiles => None,
        }
    }
}

/// Whether a tree is what a start from the initial files of the generation gives, as a check
/// without a copy finds it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InitialFilesCheck {
    /// The tree holds only initial files.
    InitialFiles,
    /// The tree holds something that a start from the initial files does not give.
    Changed,
}

impl InitialFilesCheck {
    /// The metric label of the outcome.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::InitialFiles => "initial_files",
            Self::Changed => "changed",
        }
    }
}

/// What a capture does with a tree.
enum Decision {
    /// The tree is what a start from the initial files gives. Nothing is copied.
    InitialFiles,
    /// The tree is copied without the bytes of the files at the paths `left_out`.
    Copy { left_out: Box<[Box<Path>]> },
}

/// Whether the tree at the mark `now` is the tree of `since`.
pub(super) fn unchanged(now: &TreeMark, since: Option<&TreeMark>) -> bool {
    since.is_some_and(|since| now.generation == since.generation && now.changes == since.changes)
}

/// How a save of the tree at the mark `now` can compare it with the tree of `since`: by size and
/// modification time when `since` is a mark of the same generation with the times of a save, and
/// only calls whose times the kernel gave ran since it.
pub(super) fn detection(now: &TreeMark, since: Option<&TreeMark>) -> ChangeDetection {
    match since {
        Some(since)
            if since.saved_times
                && now.generation == since.generation
                && now.carried == since.carried =>
        {
            ChangeDetection::SizeMtime
        }
        _ => ChangeDetection::Full,
    }
}

/// The time that a capture keeps the calls stopped after the last call ended, when it copied a
/// changed tree. A change after the capture then never gets the modification time of a change
/// before it. This is two ticks of a kernel with 100 ticks each second.
pub(super) const TIMESTAMP_SETTLE: Duration = Duration::from_millis(20);

/// Gives the mark of the tree of `filesystem` now. Use it for the baseline of a start, before any
/// call runs.
pub(crate) fn tree_mark<Stage: FilesystemStage, Adapter: SandboxFilesystemAdapter>(
    filesystem: &AgentFilesystem<Stage, Adapter>,
) -> TreeMark {
    filesystem
        .generation
        .as_ref()
        .expect("agent filesystem generation already consumed")
        .registry
        .baseline_mark()
}

/// Why a capture did not copy a filesystem.
#[derive(Debug)]
pub(crate) enum CaptureError {
    /// The generation is sealed or invalidated.
    Invalidated,
    /// A filesystem call was still open when the wait ended.
    Busy,
    /// The copy or its record failed.
    Sandbox(FilesystemStorageError),
}

impl Display for CaptureError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalidated => formatter.write_str("agent filesystem access is revoked"),
            Self::Busy => formatter.write_str("agent filesystem has an open call"),
            Self::Sandbox(error) => Display::fmt(error, formatter),
        }
    }
}

impl CaptureError {
    /// The metric label of the error.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Invalidated => "invalidated",
            Self::Sandbox(_) => "failed",
        }
    }
}

impl std::error::Error for CaptureError {}

/// The record of a capture, next to `tree/` in the capture directory.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct CaptureRecord {
    /// The initial-file declarations of the component revision, in path order.
    pub(super) initial_files: Box<[InitialAgentFile]>,
    /// The entity-provisioned file declarations, in path order.
    pub(super) provisioned_files: Box<[InitialAgentFile]>,
    /// The paths of the read-only files whose bytes the tree leaves out, in path order. A
    /// read-only declaration of the record is at each of these paths and gives the content.
    pub(super) left_out: Box<[Box<Path>]>,
    /// The files with more than one name, as the copy found them.
    pub(super) link_groups: Box<[LinkGroup]>,
}

impl CaptureRecord {
    /// Reads the record from the capture directory `directory`.
    async fn read(directory: &HostPath) -> Result<Self, Error> {
        let path = directory
            .child(OsStr::new(RECORD_FILE))
            .map_err(|error| Error::Sandbox(error.into()))?;
        let bytes = tokio::fs::read(path.as_path()).await.map_err(|error| {
            record_error(anyhow::Error::new(error).context("read the filesystem capture record"))
        })?;
        serde_json::from_slice(&bytes).map_err(|error| {
            record_error(anyhow::Error::new(error).context("decode the filesystem capture record"))
        })
    }
}

fn record_error(source: anyhow::Error) -> Error {
    Error::Baseline(Box::new(RestoreError {
        class: RestoreClass::Fixed,
        source,
    }))
}

/// Copies a resident filesystem into a new host directory when it changed, and leaves the
/// filesystem resident.
///
/// Use this only at a boundary. The capture stops new filesystem calls (`begin_transition`),
/// waits for the calls that are open (`wait_for_calls`), reads the counters of the generation, and
/// then decides:
///
/// - When the counters equal `since`, the tree is the tree of `since`. The result is
///   [`CaptureOutcome::Unchanged`], and the capture makes no host directory.
/// - When the tree is what a start from the initial files gives, the result is
///   [`CaptureOutcome::InitialFiles`] with the mark of the tree, and the capture makes no host
///   directory. That is true when each declaration is a read-only initial file, each of these
///   files is the file of its declaration at its declared path and has a single name, the tree
///   holds nothing else except the directories on the way to these files, and no call outside an
///   install put a chosen modification time at a path. The check does not compare the
///   modification times of the directories: a time that the kernel gave comes back from a replay
///   as a new time too.
/// - Otherwise the capture copies the tree. Then it keeps the calls stopped until 20 ms after the
///   last call ended, then finishes its admission transition to reopen calls. The detection is
///   [`ChangeDetection::SizeMtime`] when `since` is a mark of this generation with the times of a
///   save, and only calls whose times the kernel gave ran since it. Otherwise it is
///   [`ChangeDetection::Full`].
///
/// The capture directory holds `tree/` and `record.json`. The tree is the whole filesystem minus
/// each read-only initial or entity-provisioned file that has a single name and is the file of its
/// declaration at its declared path: a regular file with the declared content and without write
/// permission. The tree holds a file with more than one name once. The record gives the paths
/// whose bytes the tree leaves out, the hard-link groups and the declarations.
///
/// The wait for open calls ends at `wait`. A call that is still open then gives `Busy`, and the
/// filesystem opens again at once. A guest that keeps such a call can never be captured, but the
/// capture never blocks it either.
///
/// A call can stay open at a boundary, when no invocation runs. `wasi:io/streams`
/// `output-stream.write` does not block by contract. The guest can call it and return from the
/// invocation without `flush` and without a poll of the stream. On the host,
/// `AgentFileOutputStream::write` (`wasi_filesystem/p2/types.rs`) calls
/// `route_output_stream_chunk`, which calls `route_agent_write`. That takes the generation call
/// lease at once (`lease_call`) and gives a `FilesystemCall` that has not started. The stream
/// keeps the call in `AgentFileOutputState::Waiting` until the guest polls the stream. The lease
/// goes away only when the call completes or is dropped. `wait_for_calls` counts leases, so
/// without a limit the capture waits for a write that nobody drives. Unload does not see this,
/// because it drops the wasm store, with the stream and the lease, before it waits. wasi-libc
/// always uses `blocking-write-and-flush`, so guests built on it do not do this. A hand-written
/// component or a faulty SDK can. The limit turns a stopped agent into a skipped capture. Keep
/// the limit also if the stream later takes its lease at the first poll.
pub(crate) fn capture<Adapter: SandboxFilesystemAdapter>(
    filesystem: &ResidentFilesystem<Adapter>,
    wait: Duration,
    since: Option<TreeMark>,
) -> impl Future<Output = Result<CaptureOutcome, CaptureError>> + Send + 'static {
    fenced(
        filesystem,
        wait,
        move |generation| async move {
            let (number, counters) = generation.registry.counters();
            if unchanged(&counters.captured_mark(number), since.as_ref()) {
                return Ok(CaptureOutcome::Unchanged);
            }
            Ok(match copy_fenced(&generation).await? {
                WholeCapture::InitialFiles => CaptureOutcome::InitialFiles {
                    mark: counters.mark(number),
                },
                WholeCapture::Captured { capture, mark } => CaptureOutcome::Captured {
                    capture,
                    mark,
                    detection: detection(&mark, since.as_ref()),
                },
            })
        },
        CaptureOutcome::into_copy,
    )
}

/// Copies a resident filesystem into a new host directory, and leaves the filesystem resident, as
/// [`capture`] does without a mark to compare with. The result is never an unchanged tree, and a
/// save of the copy reads each file.
pub(crate) fn capture_whole<Adapter: SandboxFilesystemAdapter>(
    filesystem: &ResidentFilesystem<Adapter>,
    wait: Duration,
) -> impl Future<Output = Result<WholeCapture, CaptureError>> + Send + 'static {
    fenced(
        filesystem,
        wait,
        |generation| async move { copy_fenced(&generation).await },
        WholeCapture::into_copy,
    )
}

/// Tells whether a resident filesystem is what a start from the initial files of the generation
/// gives, by the rule of [`capture`], and leaves the filesystem resident.
///
/// Use this only at a boundary. The check stops new filesystem calls and waits for the calls that
/// are open, as [`capture`] does. It makes no host directory and copies nothing. The wait for open
/// calls ends at `wait`. A call that is still open then gives `Busy`, and the filesystem opens
/// again at once.
pub(crate) fn check_initial_files<Adapter: SandboxFilesystemAdapter>(
    filesystem: &ResidentFilesystem<Adapter>,
    wait: Duration,
) -> impl Future<Output = Result<InitialFilesCheck, CaptureError>> + Send + 'static {
    fenced(
        filesystem,
        wait,
        |generation| async move { check_fenced(&generation).await },
        |_| None,
    )
}

/// Runs `run` in a task of the module while no filesystem call runs. The task stops new calls,
/// waits up to `wait` for the open calls, runs `run`, and opens the filesystem again. A copy that
/// the caller does not take, because it went away, is discarded.
fn fenced<Adapter, Outcome, Run, Running>(
    filesystem: &ResidentFilesystem<Adapter>,
    wait: Duration,
    run: Run,
    copy: fn(Outcome) -> Option<FilesystemCapture>,
) -> impl Future<Output = Result<Outcome, CaptureError>> + Send + 'static
where
    Adapter: SandboxFilesystemAdapter,
    Outcome: Send + 'static,
    Run: FnOnce(Arc<FilesystemGeneration<Adapter>>) -> Running + Send + 'static,
    Running: Future<Output = Result<Outcome, CaptureError>> + Send,
{
    let generation = Arc::clone(
        filesystem
            .generation
            .as_ref()
            .expect("agent filesystem generation already consumed"),
    );
    let (sender, receiver) = tokio::sync::oneshot::channel();
    spawn_module_task(async move {
        let result = complete_capture(generation, wait, run).await;
        if let Err(Ok(outcome)) = sender.send(result)
            && let Some(unobserved) = copy(outcome)
            && let Err(error) = unobserved.discard().await
        {
            tracing::warn!(error = %error, "Failed to discard an unobserved filesystem capture");
        }
    });
    async move {
        receiver
            .await
            .expect("module-owned filesystem capture stopped unexpectedly")
    }
}

async fn complete_capture<Adapter, Outcome, Run, Running>(
    generation: Arc<FilesystemGeneration<Adapter>>,
    wait: Duration,
    run: Run,
) -> Result<Outcome, CaptureError>
where
    Adapter: SandboxFilesystemAdapter,
    Run: FnOnce(Arc<FilesystemGeneration<Adapter>>) -> Running,
    Running: Future<Output = Result<Outcome, CaptureError>>,
{
    let transition = generation
        .registry
        .begin_transition()
        .map_err(|error| match error {
            AccessError::Transitioning => CaptureError::Busy,
            AccessError::Revoked
            | AccessError::WrongGeneration
            | AccessError::ReadOnly
            | AccessError::NotPermitted
            | AccessError::NotAFile => CaptureError::Invalidated,
        })?;
    let result = match tokio::time::timeout(wait, generation.registry.wait_for_calls()).await {
        Ok(()) => run(Arc::clone(&generation)).await,
        Err(_) => Err(CaptureError::Busy),
    };
    transition.finish();
    result
}

/// Decides and copies while no call runs.
async fn copy_fenced<Adapter: SandboxFilesystemAdapter>(
    generation: &FilesystemGeneration<Adapter>,
) -> Result<WholeCapture, CaptureError> {
    let (number, counters) = generation.registry.counters();
    let mark = counters.captured_mark(number);
    let captured = capture_into_scratch(generation, counters.has_chosen_times()).await?;
    let Some(capture) = captured else {
        return Ok(WholeCapture::InitialFiles);
    };
    let last = generation
        .registry
        .last_effect_completion_millis
        .load(std::sync::atomic::Ordering::Acquire);
    if let Some(remaining) = settle_delay(last, std::time::SystemTime::now()) {
        tokio::time::sleep(remaining).await;
    }
    Ok(WholeCapture::Captured { capture, mark })
}

/// Decides, while no call runs, whether the tree is what a start from the initial files gives.
async fn check_fenced<Adapter: SandboxFilesystemAdapter>(
    generation: &FilesystemGeneration<Adapter>,
) -> Result<InitialFilesCheck, CaptureError> {
    let (_, counters) = generation.registry.counters();
    let sandbox = generation.sandbox.read().await;
    let sandbox = sandbox.as_ref().ok_or(CaptureError::Invalidated)?;
    let state = Arc::clone(&generation.initial_files.lock().unwrap());
    let facts = GenerationFacts::of(&state, counters.has_chosen_times());
    // A tree that the facts rule out needs no read: the check makes no exclusion paths and reads
    // no file.
    if !may_hold_only_initial_files(facts) {
        return Ok(InitialFilesCheck::Changed);
    }
    let left_out = left_out_files(sandbox.as_ref(), &state)
        .await
        .map_err(CaptureError::Sandbox)?;
    Ok(
        if holds_only_initial_files(sandbox.as_ref(), &state, facts, &left_out)
            .await
            .map_err(CaptureError::Sandbox)?
        {
            InitialFilesCheck::InitialFiles
        } else {
            InitialFilesCheck::Changed
        },
    )
}

/// The time left until [`TIMESTAMP_SETTLE`] passed since the last call ended at `last_millis`
/// after the Unix epoch, or `None` when it passed at `now`.
pub(super) fn settle_delay(last_millis: u64, now: std::time::SystemTime) -> Option<Duration> {
    (std::time::UNIX_EPOCH + Duration::from_millis(last_millis) + TIMESTAMP_SETTLE)
        .duration_since(now)
        .ok()
}

/// Copies the tree into a new directory in the scratch directory, or gives `None` when the tree
/// is what a start from the initial files gives.
///
/// The read guard of the sandbox is held for the whole copy. The deletion of the filesystem takes
/// the write guard after the calls and nodes drain, and the copy holds no call or node lease, so
/// the guard is what makes the deletion wait for the copy.
async fn capture_into_scratch<Adapter: SandboxFilesystemAdapter>(
    generation: &FilesystemGeneration<Adapter>,
    chosen_times: bool,
) -> Result<Option<FilesystemCapture>, CaptureError> {
    let sandbox = generation.sandbox.read().await;
    let sandbox = sandbox.as_ref().ok_or(CaptureError::Invalidated)?;
    let state = Arc::clone(&generation.initial_files.lock().unwrap());
    let left_out = match decide(sandbox.as_ref(), &state, chosen_times)
        .await
        .map_err(CaptureError::Sandbox)?
    {
        Decision::InitialFiles => return Ok(None),
        Decision::Copy { left_out } => left_out,
    };
    let directory = HostDirectory::create_in(
        generation.scratch.path(),
        OsStr::new(&uuid::Uuid::new_v4().to_string()),
    )
    .await
    .map_err(|error| CaptureError::Sandbox(error.into()))?;
    match write_capture(sandbox.as_ref(), &state, left_out, directory.path()).await {
        Ok(()) => Ok(Some(FilesystemCapture { directory })),
        Err(error) => {
            if let Err(cleanup) = directory.discard().await {
                tracing::warn!(error = %cleanup, "Failed to discard a failed filesystem capture");
            }
            Err(CaptureError::Sandbox(error))
        }
    }
}

/// Decides what a capture does with the tree of `sandbox` with the initial files of `state`: it
/// copies nothing when the tree is what a start from the initial files gives and no call outside
/// an install put a chosen modification time at a path, which `chosen_times` tells. The caller
/// holds the read guard of the sandbox, so a deletion waits for the decision.
async fn decide<Adapter: SandboxFilesystemAdapter>(
    sandbox: &Adapter,
    state: &InitialFileState,
    chosen_times: bool,
) -> Result<Decision, FilesystemStorageError> {
    // The copy needs the left-out paths whatever the decision is.
    let left_out = left_out_files(sandbox, state).await?;
    let facts = GenerationFacts::of(state, chosen_times);
    Ok(
        if holds_only_initial_files(sandbox, state, facts, &left_out).await? {
            Decision::InitialFiles
        } else {
            Decision::Copy { left_out }
        },
    )
}

/// What a capture and a check know of a generation before they read its tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct GenerationFacts {
    /// A call outside an install put a chosen modification time at a path.
    pub(super) chosen_times: bool,
    /// The generation has entity-provisioned files.
    pub(super) provisioned: bool,
    /// An initial file of the component revision is declared read-write. A provisioned file rules
    /// out a tree of initial files by itself, so its permissions do not matter here.
    pub(super) read_write_declared: bool,
}

impl GenerationFacts {
    /// The facts of a generation with the initial files of `state`, where `chosen_times` tells
    /// whether a call put a chosen modification time at a path.
    /// It reads the declaration maps of `state` as they are and builds no other view of them.
    pub(super) fn of(state: &InitialFileState, chosen_times: bool) -> Self {
        Self {
            chosen_times,
            provisioned: !state.provisioned.is_empty(),
            read_write_declared: state
                .initial
                .values()
                .any(|file| file.permissions != AgentFilePermissions::ReadOnly),
        }
    }
}

/// Whether a tree with `facts` can hold only initial files. A chosen time, a provisioned file and a
/// read-write declaration each rule it out, because a start from the initial files does not give
/// them back as they are.
pub(super) fn may_hold_only_initial_files(facts: GenerationFacts) -> bool {
    !facts.chosen_times && !facts.provisioned && !facts.read_write_declared
}

/// Whether each of the `declared` paths holds its initial file with a single name, when `left_out`
/// of them do.
pub(super) fn every_declaration_left_out(left_out: usize, declared: usize) -> bool {
    left_out == declared
}

/// Whether a tree with `facts`, whose `left_out` read-only paths hold their initial files, still
/// needs a walk to tell if it holds only initial files. A tree that the facts allow has no
/// provisioned file, so the declarations are the initial declarations `initial`, read as they are:
/// a tree that the rules rule out costs no other view of the declarations.
pub(super) fn needs_a_walk(
    facts: GenerationFacts,
    left_out: usize,
    initial: &Declarations,
) -> bool {
    may_hold_only_initial_files(facts) && every_declaration_left_out(left_out, initial.len())
}

/// Tells whether the tree holds only what a start from the initial files gives, from the facts of
/// the generation and the read-only paths `left_out` that hold their initial files. The tree is read
/// only when the facts and the left-out paths still allow a tree of initial files. The caller holds
/// the read guard of the sandbox.
async fn holds_only_initial_files<Adapter: SandboxFilesystemAdapter>(
    sandbox: &Adapter,
    state: &InitialFileState,
    facts: GenerationFacts,
    left_out: &[Box<Path>],
) -> Result<bool, FilesystemStorageError> {
    if !needs_a_walk(facts, left_out.len(), &state.initial) {
        return Ok(false);
    }
    holds_nothing_else(sandbox, &state.declarations()).await
}

/// Stored names of one parent, or a fact that its lookup requires exact spelling.
enum DirectorySpellings {
    Exact,
    Listed(Box<[Box<OsStr>]>),
}

fn matches_stored_spelling(observed: &DirectorySpellings, name: &OsStr) -> bool {
    match observed {
        DirectorySpellings::Exact => true,
        DirectorySpellings::Listed(names) => names
            .binary_search_by(|stored| stored.as_ref().cmp(name))
            .is_ok(),
    }
}

/// Retains one spelling observation per parent in one fenced operation.
/// PathReader first checks existence and kinds without following symlink ancestors.
/// This reader keeps only names and lookup facts, never directory capabilities.
#[derive(Default)]
struct PathSpellingReader {
    directories: HashMap<Box<Path>, DirectorySpellings>,
}

impl PathSpellingReader {
    async fn agrees<Adapter: SandboxFilesystemAdapter>(
        self,
        sandbox: &Adapter,
        path: &Path,
    ) -> Result<(Self, bool), FilesystemStorageError> {
        let components = path
            .ancestors()
            .filter(|path| !path.as_os_str().is_empty())
            .collect::<Box<[&Path]>>();
        futures::stream::iter(components.iter().rev().copied())
            .map(Ok)
            .try_fold((self, true), |(mut reader, agrees), component| async move {
                if !agrees {
                    return Ok((reader, false));
                }
                let parent = component
                    .parent()
                    .expect("a declared file component has a parent");
                let name = component
                    .file_name()
                    .expect("a declared file component has a name");
                if !reader.directories.contains_key(parent) {
                    // The target's fact belongs to its parent, not to the target directory.
                    let resolved = sandbox.resolve_path_target(sandbox_path(component)).await?;
                    let exact = resolved.has_byte_exact_lookup_proof();
                    drop(resolved);
                    let observed = if exact {
                        DirectorySpellings::Exact
                    } else {
                        let mut names = directory_entries(sandbox, parent)
                            .await?
                            .into_iter()
                            .map(|entry| entry.name.into_boxed_os_str())
                            .collect::<Vec<_>>();
                        names.sort_unstable();
                        DirectorySpellings::Listed(names.into_boxed_slice())
                    };
                    reader.directories.insert(Box::from(parent), observed);
                }
                let agrees = matches_stored_spelling(
                    reader
                        .directories
                        .get(parent)
                        .expect("the parent spelling is observed"),
                    name,
                );
                Ok((reader, agrees))
            })
            .await
    }
}

/// Finds read-only declared paths whose exact stored spelling holds the declared initial file
/// with a single name. A capture leaves out their bytes. The result is in path order.
async fn left_out_files<Adapter: SandboxFilesystemAdapter>(
    sandbox: &Adapter,
    state: &InitialFileState,
) -> Result<Box<[Box<Path>]>, FilesystemStorageError> {
    let read_only = state
        .declarations()
        .into_iter()
        .filter(|(_, file)| file.permissions == AgentFilePermissions::ReadOnly)
        .collect::<BTreeMap<&Path, &InitialAgentFile>>();
    futures::stream::iter(read_only)
        .map(Ok)
        .try_fold(
            (
                PathReader::default(),
                PathSpellingReader::default(),
                Vec::new(),
            ),
            |(reader, spellings, mut paths), (path, declared)| async move {
                let (reader, lookup) = reader.read(sandbox, path).await?;
                let (spellings, agrees) = if let PathLookup::Found(attributes) = lookup
                    && attributes.link_count == 1
                    && holds_initial_file(
                        sandbox,
                        path,
                        declared,
                        state.installed.get(path),
                        &attributes,
                    )
                    .await?
                {
                    spellings.agrees(sandbox, path).await?
                } else {
                    (spellings, false)
                };
                if agrees {
                    paths.push(Box::from(path));
                }
                Ok((reader, spellings, paths))
            },
        )
        .await
        .map(|(_, _, paths)| paths.into_boxed_slice())
}

/// Tells whether the tree holds nothing but the paths of `declarations` and the directories on the
/// way to them.
///
/// The function reads each such directory one time, and stops at the first entry that is not a
/// declared path or a directory on the way to one.
async fn holds_nothing_else<Adapter: SandboxFilesystemAdapter>(
    sandbox: &Adapter,
    declarations: &DeclarationView<'_>,
) -> Result<bool, FilesystemStorageError> {
    let directories = declarations
        .keys()
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|ancestor| !ancestor.as_os_str().is_empty())
        .collect::<HashSet<&Path>>();
    let expected = |path: &Path, kind: SandboxObjectKind| match kind {
        SandboxObjectKind::Directory => directories.contains(path),
        _ => declarations.contains_key(path),
    };
    // The pending directories are a stack that the read pushes to and pops from.
    futures::stream::try_unfold(vec![Box::<Path>::from(Path::new(""))], |mut pending| {
        let expected = &expected;
        async move {
            let Some(directory) = pending.pop() else {
                return Ok(None);
            };
            let entries = directory_entries(sandbox, &directory).await?;
            let agrees = entries
                .iter()
                .all(|entry| expected(&directory.join(&entry.name), entry.kind));
            // A directory that does not agree ends the read, so no other directory is read.
            if agrees {
                pending.extend(
                    entries
                        .into_iter()
                        .filter(|entry| entry.kind == SandboxObjectKind::Directory)
                        .map(|entry| directory.join(entry.name).into_boxed_path()),
                );
            } else {
                pending.clear();
            }
            Ok::<_, FilesystemStorageError>(Some((agrees, pending)))
        }
    })
    .try_fold(true, |holds, agrees| {
        std::future::ready(Ok(holds && agrees))
    })
    .await
}

/// Copies the tree into `directory`, without the bytes of the files at the paths `left_out`, and
/// writes the record next to it.
async fn write_capture<Adapter: SandboxFilesystemAdapter>(
    sandbox: &Adapter,
    state: &InitialFileState,
    left_out: Box<[Box<Path>]>,
    directory: &HostPath,
) -> Result<(), FilesystemStorageError> {
    let tree = directory.child(OsStr::new(TREE_DIRECTORY))?;
    tokio::fs::create_dir(tree.as_path())
        .await
        .map_err(|error| {
            FilesystemStorageError::io(
                "create filesystem capture tree",
                Some(tree.as_path()),
                error,
            )
        })?;
    let excluded = Arc::new(TreeExclusions::new(left_out.iter()));
    let link_groups = sandbox
        .copy_contents(SandboxPath::at_root(""), excluded, &tree)
        .await?;
    let record = CaptureRecord {
        initial_files: sorted_declarations(&state.initial),
        provisioned_files: sorted_declarations(&state.provisioned),
        left_out,
        link_groups,
    };
    let record_path = directory.child(OsStr::new(RECORD_FILE))?;
    let bytes = serde_json::to_vec(&record).map_err(|error| {
        FilesystemStorageError::io(
            "encode filesystem capture record",
            Some(record_path.as_path()),
            std::io::Error::other(error),
        )
    })?;
    tokio::fs::write(record_path.as_path(), bytes)
        .await
        .map_err(|error| {
            FilesystemStorageError::io(
                "write filesystem capture record",
                Some(record_path.as_path()),
                error,
            )
        })
}

fn sorted_files(files: &[InitialAgentFile]) -> Box<[InitialAgentFile]> {
    files
        .iter()
        .map(|file| (file.path.to_rel_string(), file))
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .cloned()
        .collect()
}

fn sorted_declarations(declarations: &Declarations) -> Box<[InitialAgentFile]> {
    declarations
        .iter()
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .map(|file| InitialAgentFile::clone(file))
        .collect()
}

/// Puts the baseline of a `Reconstructing` filesystem in place. Reconstructing -> Reconstructing.
///
/// Without a restore, the function seeds the initial files of `prepared` on the empty tree. With a
/// restore, it seeds the restored tree, makes the other names of each hard-link group of its
/// record, and seeds each left-out file of the record as a read-only file with the content of its
/// recorded declaration. The tree then equals the tree at the capture. Then the initial-file rule
/// runs from the declarations of the record to the declarations of `prepared` and the provisioned
/// declarations of the record. With equal declarations, the rule changes nothing. The restore goes
/// into its own directory in the scratch directory, which is discarded at the end. Callers run this
/// once, before replay access is requested. Success enables replay access. Any failure seals the
/// returned filesystem for cleanup.
pub(crate) fn materialize_baseline<
    Adapter: SandboxFilesystemAdapter,
    Restore: RestoreTree + 'static,
>(
    filesystem: ReconstructingFilesystem<Adapter>,
    prepared: PreparedInitialFiles,
    restore: Option<Restore>,
) -> impl Future<Output = Result<ReconstructingFilesystem<Adapter>, ReconstructionFailure<Adapter>>>
+ Send
+ 'static {
    let (generation, stage) = filesystem.into_parts();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    spawn_module_task(async move {
        let result = complete_baseline(generation, stage, prepared, restore).await;
        if let Err(unobserved) = sender.send(result) {
            drop(unobserved);
        }
    });
    async move {
        receiver
            .await
            .expect("module-owned baseline materialization stopped unexpectedly")
    }
}

async fn complete_baseline<Adapter: SandboxFilesystemAdapter, Restore: RestoreTree>(
    generation: Arc<FilesystemGeneration<Adapter>>,
    mut stage: Reconstructing,
    prepared: PreparedInitialFiles,
    restore: Option<Restore>,
) -> Result<ReconstructingFilesystem<Adapter>, ReconstructionFailure<Adapter>> {
    if stage.initial_files_materialized || stage.replay_drained {
        return Err(ReconstructionFailure {
            filesystem: sealed_filesystem(generation, stage.meter),
            source: Error::RuntimeInvalidated,
        });
    }
    let sandbox = generation.sandbox.read().await.as_ref().cloned();
    let result = match (sandbox, restore) {
        (None, _) => Err(Error::RuntimeInvalidated),
        (Some(sandbox), None) => {
            install_initial_files(&generation, sandbox.as_ref(), prepared).await
        }
        (Some(sandbox), Some(restore)) => {
            restore_baseline(&generation, sandbox.as_ref(), prepared, restore).await
        }
    };
    match result {
        Ok(state) => {
            *generation.initial_files.lock().unwrap() = Arc::new(state);
            stage.initial_files_materialized = true;
            generation.registry.enable_replay_access();
            Ok(AgentFilesystem {
                generation: Some(generation),
                stage: Some(stage),
            })
        }
        Err(source) => Err(ReconstructionFailure {
            filesystem: sealed_filesystem(generation, stage.meter),
            source,
        }),
    }
}

/// Seeds the initial files of `prepared` on the empty tree.
async fn install_initial_files<Adapter: SandboxFilesystemAdapter>(
    generation: &FilesystemGeneration<Adapter>,
    sandbox: &Adapter,
    prepared: PreparedInitialFiles,
) -> Result<InitialFileState, Error> {
    let (initial, sources) = prepared.into_parts();
    let installed = install(
        generation,
        sandbox,
        sources,
        &DeclarationView::new(),
        &HashMap::new(),
        &declaration_view([&initial]),
        &HashMap::new(),
    )
    .await?;
    Ok(InitialFileState {
        initial: Arc::new(initial),
        provisioned: Arc::default(),
        installed,
    })
}

/// Restores into a new scratch directory, puts the baseline in place, and discards the directory.
///
/// A failure to discard the directory is logged and does not change the result. The next startup
/// cleans the scratch directory.
async fn restore_baseline<Adapter: SandboxFilesystemAdapter, Restore: RestoreTree>(
    generation: &FilesystemGeneration<Adapter>,
    sandbox: &Adapter,
    prepared: PreparedInitialFiles,
    restore: Restore,
) -> Result<InitialFileState, Error> {
    let directory = HostDirectory::create_in(
        generation.scratch.path(),
        OsStr::new(&uuid::Uuid::new_v4().to_string()),
    )
    .await
    .map_err(|error| Error::Sandbox(error.into()))?;
    let restored = restore_from(generation, sandbox, prepared, restore, directory.path()).await;
    if let Err(cleanup) = directory.discard().await {
        tracing::warn!(error = %cleanup, "Failed to discard a filesystem restore directory");
    }
    restored
}

/// Restores into `directory` and puts the baseline in place.
///
/// The order is: the restore, the seed of the restored tree, the other names of each hard-link
/// group, a seed of each left-out file with the content of its recorded declaration, and the
/// modification times of the root and of each directory that got a name from a link or a left-out
/// seed, from the same directories under `tree/`. The tree then equals the tree at the capture,
/// except in the times of the left-out files. Then the initial-file rule runs from the
/// declarations of the record to the declarations of `prepared` and the provisioned declarations
/// of the record, as an automatic update runs it.
///
/// A retry of the seed of the restored tree first removes all that is under the root, because a
/// failed seed keeps the entries it made. When the seed fails, what its attempts made stays for the
/// cleanup of the sealed filesystem, as every failure of the baseline does.
async fn restore_from<Adapter: SandboxFilesystemAdapter, Restore: RestoreTree>(
    generation: &FilesystemGeneration<Adapter>,
    sandbox: &Adapter,
    prepared: PreparedInitialFiles,
    restore: Restore,
    directory: &HostPath,
) -> Result<InitialFileState, Error> {
    let saved_times = restore.gives_saved_times();
    restore
        .restore(directory.as_path())
        .await
        .map_err(|error| Error::Baseline(Box::new(error)))?;
    let CaptureRecord {
        initial_files,
        provisioned_files,
        left_out,
        link_groups,
    } = CaptureRecord::read(directory).await?;
    let provisioned = declarations_of(
        provisioned_files.into_vec(),
        "restore unique entity-provisioned file declaration",
    )?;
    let recorded = declarations_of(
        initial_files.into_vec(),
        "restore unique initial-file declaration",
    )?;
    let old = declaration_view([&recorded, &provisioned]);
    let captured = captured_declarations(&old, &left_out)?;
    let left_out_sources =
        InitialFileSources::new(Arc::clone(&prepared.loader), prepared.environment_id);
    let (initial, sources) = prepared.into_parts();
    validate_compatible(
        &declaration_view([&provisioned]),
        &declaration_view([&initial]),
    )?;
    let tree = directory
        .child(OsStr::new(TREE_DIRECTORY))
        .map_err(|error| Error::Sandbox(error.into()))?;
    seed_with_retry(
        generation,
        sandbox,
        SeedEntry {
            source: tree.clone(),
            target: SandboxPath::at_root(""),
            access: SeedAccess::FromSource,
            placement: SeedPlacement::CreateNew,
        },
        RetryPreparation::EmptyRoot,
    )
    .await?;
    link_other_names(sandbox, &link_groups).await?;
    // The captured declarations describe the restored tree, in which each left-out path is empty.
    // An install from them to the declarations of the record seeds each left-out file there.
    let seeded = install(
        generation,
        sandbox,
        left_out_sources,
        &captured,
        &HashMap::new(),
        &old,
        &HashMap::new(),
    )
    .await?;
    restore_directory_times(
        sandbox,
        &tree,
        directories_with_changed_times(&link_groups, &left_out),
    )
    .await?;
    let new = declaration_view([&initial, &provisioned]);
    generation
        .registry
        .record_restore(RestoredTimes::of(saved_times, old == new));
    let states = observe(sandbox, &old, &new, &seeded)
        .await
        .map_err(|source| classify_startup_error(generation, source))?;
    let installed = install(generation, sandbox, sources, &old, &seeded, &new, &states).await?;
    Ok(InitialFileState {
        initial: Arc::new(initial),
        provisioned: Arc::new(provisioned),
        installed,
    })
}

/// Gives the directories whose modification times a restore sets again: the root, which is the
/// empty path, and each directory that gets a name from a link of `link_groups` or from a seed of a
/// path of `left_out`. The seed into the root keeps the time of the root, and a name that a link or
/// a seed adds to a directory changes the time of that directory.
fn directories_with_changed_times<'a>(
    link_groups: &'a [LinkGroup],
    left_out: &'a [Box<Path>],
) -> BTreeSet<&'a Path> {
    std::iter::once(Path::new(""))
        .chain(
            link_groups
                .iter()
                .flat_map(|group| group.others.iter())
                .filter_map(|other| other.parent()),
        )
        .chain(left_out.iter().filter_map(|path| path.parent()))
        .collect()
}

/// Gives `declarations` without the paths `left_out`. Refuses a left-out path that has no read-only
/// declaration, because a restore cannot seed a file at it.
fn captured_declarations<'a>(
    declarations: &DeclarationView<'a>,
    left_out: &[Box<Path>],
) -> Result<DeclarationView<'a>, Error> {
    let left_out = left_out
        .iter()
        .map(AsRef::as_ref)
        .collect::<HashSet<&Path>>();
    match left_out.iter().find(|path| {
        !declarations
            .get(**path)
            .is_some_and(|file| file.permissions == AgentFilePermissions::ReadOnly)
    }) {
        Some(path) => Err(record_error(anyhow::anyhow!(
            "the filesystem capture record leaves out {} without a read-only declaration",
            path.display()
        ))),
        None => Ok(declarations
            .iter()
            .filter(|(path, _)| !left_out.contains(*path))
            .map(|(path, file)| (*path, *file))
            .collect()),
    }
}

/// Gives each directory in `directories` the modification time of the same directory under
/// `tree`, in path order. The root is the empty path.
async fn restore_directory_times<Adapter: SandboxFilesystemAdapter>(
    sandbox: &Adapter,
    tree: &HostPath,
    directories: BTreeSet<&Path>,
) -> Result<(), Error> {
    futures::stream::iter(directories)
        .map(Ok)
        .try_for_each(|directory| async move {
            let source = tree.as_path().join(directory);
            let modified = tokio::fs::symlink_metadata(&source)
                .await
                .and_then(|metadata| metadata.modified())
                .map_err(|error| {
                    FilesystemStorageError::io(
                        "read the time of a restored directory",
                        Some(&source),
                        error,
                    )
                })?;
            sandbox
                .set_path_times(
                    sandbox_path(directory),
                    SandboxFollow::No,
                    SandboxTimeChanges {
                        accessed: SandboxTimeChange::Keep,
                        modified: SandboxTimeChange::Set(modified),
                    },
                )
                .await
                .map_err(Error::Sandbox)
        })
        .await
}

/// Makes the other names of each group into hard links to its first name.
async fn link_other_names<Adapter: SandboxFilesystemAdapter>(
    sandbox: &Adapter,
    groups: &[LinkGroup],
) -> Result<(), Error> {
    futures::stream::iter(groups)
        .map(Ok)
        .try_for_each(|group| async move {
            futures::stream::iter(group.others.iter())
                .map(Ok)
                .try_for_each(|other| async move {
                    sandbox
                        .hard_link(
                            SandboxPath::at_root(&*group.first),
                            SandboxPath::at_root(&**other),
                        )
                        .await
                        .map_err(Error::Sandbox)
                })
                .await
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::sandbox::{
        SandboxDirectoryEntry, ScriptedSandboxFilesystemProvisioning,
    };

    use test_r::test;

    #[test]
    fn capture_spelling_matches_raw_names_without_case_or_unicode_folding() {
        let observed = DirectorySpellings::Listed(Box::new([
            Box::<OsStr>::from(OsStr::new("A.txt")),
            Box::<OsStr>::from(OsStr::new("caf\u{e9}.txt")),
        ]));
        assert!(matches_stored_spelling(&observed, OsStr::new("A.txt")));
        assert!(matches_stored_spelling(
            &observed,
            OsStr::new("caf\u{e9}.txt")
        ));
        assert!(!matches_stored_spelling(&observed, OsStr::new("a.txt")));
        assert!(!matches_stored_spelling(
            &observed,
            OsStr::new("cafe\u{301}.txt")
        ));
        assert!(!matches_stored_spelling(
            &observed,
            OsStr::new("another.txt")
        ));
    }

    #[test]
    async fn capture_spelling_reuses_listed_parents_and_keeps_siblings_distinct() {
        let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
        control.push_path_resolution(11, "a", Some(12));
        control.push_path_resolution(12, "f", None);
        [
            (
                1,
                vec![SandboxDirectoryEntry {
                    name: "a".into(),
                    kind: SandboxObjectKind::Directory,
                }],
            ),
            (
                2,
                vec![
                    SandboxDirectoryEntry {
                        name: "g".into(),
                        kind: SandboxObjectKind::File,
                    },
                    SandboxDirectoryEntry {
                        name: "f".into(),
                        kind: SandboxObjectKind::File,
                    },
                ],
            ),
        ]
        .into_iter()
        .for_each(|(id, entries)| {
            control.push_open(Ok(SandboxHandle::scripted_directory(id)));
            control.push_read_directory(Ok(entries));
            control.push_close(Ok(()));
        });
        let sandbox = ScriptedSandboxFilesystem::create_fresh(
            provisioning,
            SandboxFilesystemName::new(
                "environment".into(),
                "component".into(),
                "filesystem".into(),
            )
            .unwrap(),
            None,
        )
        .await
        .unwrap();
        let reader = PathSpellingReader::default();
        let (reader, first) = reader.agrees(&sandbox, Path::new("a/f")).await.unwrap();
        assert!(first);
        let (reader, second) = reader.agrees(&sandbox, Path::new("a/g")).await.unwrap();
        assert!(second);
        let (reader, missing) = reader
            .agrees(&sandbox, Path::new("a/absent"))
            .await
            .unwrap();
        assert!(!missing);
        assert_eq!(reader.directories.len(), 2);
        let calls = control.calls().into_boxed_slice();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("resolve_path_target("))
                .count(),
            2
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("read_directory("))
                .count(),
            2
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("close("))
                .count(),
            2
        );
        let resolved = calls
            .iter()
            .filter(|call| call.starts_with("resolve_path_target("))
            .map(String::as_str)
            .collect::<Box<[_]>>();
        let expected = ["a", "a/f"].map(|path| {
            format!(
                "resolve_path_target(target={:?})",
                SandboxPath::at_root(path)
            )
            .into_boxed_str()
        });
        assert_eq!(&*resolved, &expected.each_ref().map(|call| call.as_ref()));
    }

    #[test]
    async fn capture_spelling_propagates_resolution_errors_before_directory_reads() {
        let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
        control.push_path_resolution_error(FilesystemStorageError::io(
            "resolve stored spelling",
            Some(Path::new("a")),
            std::io::ErrorKind::PermissionDenied.into(),
        ));
        let sandbox = ScriptedSandboxFilesystem::create_fresh(
            provisioning,
            SandboxFilesystemName::new(
                "environment".into(),
                "component".into(),
                "filesystem".into(),
            )
            .unwrap(),
            None,
        )
        .await
        .unwrap();
        let Err(error) = PathSpellingReader::default()
            .agrees(&sandbox, Path::new("a/f"))
            .await
        else {
            panic!("a resolution failure must not become a spelling match");
        };
        assert_eq!(
            error.io_error().map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied)
        );
        assert!(error.to_string().contains("resolve stored spelling"));
        assert!(!control.calls().iter().any(|call| call.starts_with("open(")));
    }

    #[test]
    async fn capture_spelling_closes_after_listing_failure_and_keeps_the_first_error() {
        let (provisioning, control) = ScriptedSandboxFilesystemProvisioning::new();
        control.push_path_resolution(11, "a", Some(12));
        control.push_open(Ok(SandboxHandle::scripted_directory(1)));
        control.push_read_directory(Err(FilesystemStorageError::io(
            "read stored names",
            Some(Path::new("")),
            std::io::ErrorKind::PermissionDenied.into(),
        )));
        control.push_close(Err(FilesystemStorageError::from(
            OperationContext::verification("close stored names", Some(Path::new(""))),
        )));
        let sandbox = ScriptedSandboxFilesystem::create_fresh(
            provisioning,
            SandboxFilesystemName::new(
                "environment".into(),
                "component".into(),
                "filesystem".into(),
            )
            .unwrap(),
            None,
        )
        .await
        .unwrap();
        let Err(error) = PathSpellingReader::default()
            .agrees(&sandbox, Path::new("a/f"))
            .await
        else {
            panic!("a listing failure must not become a spelling match");
        };
        assert_eq!(
            error.io_error().map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied)
        );
        assert!(error.to_string().contains("read stored names"));
        assert_eq!(
            control
                .calls()
                .iter()
                .filter(|call| call.starts_with("close("))
                .count(),
            1
        );
    }

    #[test]
    fn the_changed_directories_are_the_root_and_the_parents_of_the_links_and_the_left_out_files() {
        let path = |path: &str| Box::<Path>::from(Path::new(path));
        let link_groups = [LinkGroup {
            first: path("a/first"),
            others: Box::new([path("b/c/second"), path("b/c/third")]),
        }];
        let left_out = [path("d/kept")];

        assert_eq!(
            directories_with_changed_times(&link_groups, &left_out),
            BTreeSet::from([Path::new(""), Path::new("b/c"), Path::new("d")])
        );
    }
}
