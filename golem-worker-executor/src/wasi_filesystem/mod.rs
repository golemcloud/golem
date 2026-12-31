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

use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::durable_host::authorization::targets::{
    CanonicalGuestPath, TargetError, agent_owner, filesystem_target,
};
use crate::durable_host::{DurableWorkerCtx, LiveAuthorizationPermit, filesystem_gone};
use crate::services::agent_filesystem::{
    self as agent_filesystem, AccessMode, AttributeChanges, Error as AgentFilesystemError,
    File as AgentFile, FileDisposition, FilesystemCall, FilesystemGenerationHandle, FlushLevel,
    Follow, NamespaceEdit, ObjectKind, OpenNode, OpenOptions, Opened, PathTarget, Target,
    TimeChange, TimeChanges, WritePlacement, WriteResult,
};
use crate::workerctx::WorkerCtx;
use bytes::Bytes;
use golem_common::SafeDisplay;
use golem_common::model::card::{FilesystemVerb, PermissionTarget};
use golem_common::model::oplog::HostRequestFileSystemPermissionCheck;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use metrohash::MetroHash128;
use wasmtime::component::{Resource, ResourceTableError};

pub(crate) mod p2;
pub(crate) mod p3;
pub(crate) mod recipe;

#[derive(Clone)]
pub(crate) struct AgentDescriptor {
    node: Arc<Mutex<OpenNode>>,
    path: Arc<PathBuf>,
}

impl AgentDescriptor {
    /// Wraps an opened agent-filesystem node and its guest path for use as a P2 or P3 descriptor.
    /// Clones share both values so streams and resource-table entries refer to the same open node.
    pub(crate) fn new(node: OpenNode, path: PathBuf) -> Self {
        Self {
            node: Arc::new(Mutex::new(node)),
            path: Arc::new(path),
        }
    }

    /// Runs a P2/P3 descriptor operation while holding the shared open-node lock.
    pub(crate) fn with_node<T>(&self, function: impl FnOnce(&OpenNode) -> T) -> T {
        function(&self.node.lock().unwrap())
    }

    /// Runs a two-descriptor operation with both open nodes locked in a stable order.
    /// Aliases are locked once, avoiding self-deadlock during P2/P3 identity checks.
    pub(crate) fn with_nodes<T>(
        left: &Self,
        right: &Self,
        function: impl FnOnce(&OpenNode, &OpenNode) -> T,
    ) -> T {
        if Arc::ptr_eq(&left.node, &right.node) {
            let node = left.node.lock().unwrap();
            return function(&node, &node);
        }
        if Arc::as_ptr(&left.node).addr() < Arc::as_ptr(&right.node).addr() {
            let left_node = left.node.lock().unwrap();
            let right_node = right.node.lock().unwrap();
            function(&left_node, &right_node)
        } else {
            let right_node = right.node.lock().unwrap();
            let left_node = left.node.lock().unwrap();
            function(&left_node, &right_node)
        }
    }

    /// Returns the guest-visible path recorded when this P2/P3 descriptor was opened.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Resolves a descriptor-relative WASI path into the canonical absolute guest path used by
/// filesystem permission targets. Resolution cannot escape the descriptor's guest path.
pub(crate) fn agent_descriptor_guest_path(
    descriptor: &AgentDescriptor,
    relative: &str,
) -> Result<CanonicalGuestPath, TargetError> {
    canonical_guest_path_from_descriptor_path(descriptor.path(), relative)
}

/// The target of the descriptor-relative `path`, or `None` when `descriptor` is a file.
///
/// A path that names the scratch directory of a tool needs no permission (see
/// [`filesystem_permission_targets`]), so its target must not lead anywhere else.
pub(crate) fn agent_path_target(
    descriptor: &AgentDescriptor,
    path: impl Into<PathBuf>,
) -> Option<PathTarget> {
    let path = path.into();
    descriptor.with_node(|node| {
        let OpenNode::Directory(directory) = node else {
            return None;
        };
        let names_scratch = directory.tool_view().is_some_and(|view| {
            path.to_str()
                .and_then(|path| agent_descriptor_guest_path(descriptor, path).ok())
                .is_some_and(|path| view.is_scratch_path(path.as_str()))
        });
        let target = PathTarget::at(directory, path);
        Some(if names_scratch {
            target.confined_to_scratch()
        } else {
            target
        })
    })
}

fn canonical_guest_path_from_descriptor_path(
    descriptor_path: &Path,
    relative: &str,
) -> Result<CanonicalGuestPath, TargetError> {
    let descriptor_path = descriptor_path
        .to_str()
        .ok_or_else(|| TargetError::InvalidPath(descriptor_path.display().to_string()))?;
    let absolute = match descriptor_path {
        "" | "." => "/".to_string(),
        path if path.starts_with('/') => path.to_string(),
        path => format!("/{path}"),
    };
    CanonicalGuestPath::new(&absolute)?.resolve(relative)
}

/// The live decision of a filesystem permission check, made before the durable call that records
/// it writes its `Start`. `Err` holds the reason of a denial, which the `Start` records.
pub(crate) async fn live_permission_decision<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
) -> Result<Result<LiveAuthorizationPermit, String>, WorkerExecutorError> {
    let targets = match filesystem_permission_targets(ctx, requests) {
        Ok(targets) => targets,
        Err(error) => return Ok(Err(error.to_safe_string())),
    };
    Ok(ctx
        .authorize_live_permissions(&targets)
        .await?
        .map_err(|error| error.to_safe_string()))
}

/// The request of the durable call that records a filesystem permission check.
pub(crate) fn permission_check_request(
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
) -> HostRequestFileSystemPermissionCheck {
    HostRequestFileSystemPermissionCheck {
        requests: requests
            .iter()
            .map(|(verb, path)| {
                let verb = match verb {
                    FilesystemVerb::Read => "read",
                    FilesystemVerb::Write => "write",
                    FilesystemVerb::List => "list",
                    FilesystemVerb::Stat => "stat",
                    FilesystemVerb::Delete => "delete",
                };
                (verb.to_string(), path.as_str().to_string())
            })
            .collect(),
    }
}

/// The permissions that `requests` need. A tool needs none for its scratch directory;
/// [`agent_path_target`] keeps the paths of such requests in it.
pub(crate) fn filesystem_permission_targets<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
) -> Result<Vec<PermissionTarget>, WorkerExecutorError> {
    let owner: golem_common::model::card::owner::FilesystemOwnerPattern = match ctx.owner_context()
    {
        golem_common::model::agent::ResolvedOwnerContext::StandaloneTool(invocation) => {
            crate::durable_host::authorization::context::standalone_permission_context(invocation)
                .owner_pattern()
                .into()
        }
        _ => agent_owner(ctx)?.into(),
    };
    let generation_handle = ctx.filesystem_generation_handle();
    let view = generation_handle.tool_view();
    Ok(requests
        .iter()
        .filter(|(_, path)| !view.is_some_and(|view| view.is_scratch_path(path.as_str())))
        .map(|(verb, path)| filesystem_target(owner.clone(), *verb, path))
        .collect())
}

/// Looks up a borrowed P2/P3 descriptor resource and clones its shared agent descriptor.
/// The resource-table entry remains owned by the caller; an invalid handle returns a table error.
pub(crate) fn get_agent_descriptor<T: 'static>(
    ctx: &mut impl AgentFilesystemResources,
    resource: &Resource<T>,
) -> Result<AgentDescriptor, ResourceTableError> {
    ctx.agent_filesystem_table()
        .get(&Resource::<AgentDescriptor>::new_borrow(resource.rep()))
        .cloned()
}

/// Inserts an agent descriptor into the shared WASI resource table and returns an owned P2/P3 handle.
/// The typed handle preserves the inserted representation and transfers table ownership to the guest.
pub(crate) fn push_agent_descriptor<T: 'static>(
    ctx: &mut impl AgentFilesystemResources,
    descriptor: AgentDescriptor,
) -> Result<Resource<T>, ResourceTableError> {
    let resource = ctx.agent_filesystem_table().push(descriptor)?;
    Ok(Resource::new_own(resource.rep()))
}

/// Consumes an owned P2/P3 descriptor handle and removes its agent descriptor from the resource table.
/// Dropping the final shared descriptor starts the agent-filesystem node close; bad ownership traps.
pub(crate) fn delete_agent_descriptor<T: 'static>(
    ctx: &mut impl AgentFilesystemResources,
    resource: Resource<T>,
) -> Result<(), ResourceTableError> {
    ctx.agent_filesystem_table()
        .delete(Resource::<AgentDescriptor>::new_own(resource.rep()))?;
    Ok(())
}

pub(crate) trait AgentFilesystemResources {
    /// Returns the resource table shared by P2 and P3 filesystem descriptors.
    fn agent_filesystem_table(&mut self) -> &mut wasmtime::component::ResourceTable;
}

impl<Ctx: WorkerCtx> AgentFilesystemResources for DurableWorkerCtx<Ctx> {
    fn agent_filesystem_table(&mut self) -> &mut wasmtime::component::ResourceTable {
        self.table()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AgentOpenRequest {
    pub(crate) create: bool,
    pub(crate) directory: bool,
    pub(crate) exclusive: bool,
    pub(crate) truncate: bool,
    pub(crate) follow: bool,
    pub(crate) read: bool,
    pub(crate) write: bool,
    pub(crate) mutate_directory: bool,
    pub(crate) unsupported_sync: bool,
}

impl AgentOpenRequest {
    pub fn permissions(
        self,
        path: CanonicalGuestPath,
    ) -> Vec<(FilesystemVerb, CanonicalGuestPath)> {
        let mut permissions = Vec::new();
        if self.read {
            permissions.push((FilesystemVerb::Read, path.clone()));
        }
        if self.write || self.create || self.truncate {
            permissions.push((FilesystemVerb::Write, path.clone()));
        }
        if self.directory {
            permissions.push((FilesystemVerb::List, path));
        }
        permissions
    }

    fn access(self, kind: ObjectKind) -> AccessMode {
        let write = if kind == ObjectKind::Directory {
            self.mutate_directory
        } else {
            self.write
        };
        match (self.read, write) {
            (false, false) => AccessMode::None,
            (true, false) => AccessMode::Read,
            (false, true) => AccessMode::Write,
            (true, true) => AccessMode::ReadWrite,
        }
    }

    fn follow(self) -> Follow {
        if self.follow { Follow::Yes } else { Follow::No }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentOpenPolicyError {
    Invalid,
    Unsupported,
    SymlinkLoop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentOpenDecision {
    ObserveAttributes,
    Open(OpenOptions),
}

pub(crate) enum AgentOpenRouteError {
    Invalid,
    Unsupported,
    SymlinkLoop,
    Filesystem(AgentFilesystemError),
    Interrupted(golem_common::model::InterruptKind),
}

impl From<AgentOpenPolicyError> for AgentOpenRouteError {
    fn from(error: AgentOpenPolicyError) -> Self {
        match error {
            AgentOpenPolicyError::Invalid => Self::Invalid,
            AgentOpenPolicyError::Unsupported => Self::Unsupported,
            AgentOpenPolicyError::SymlinkLoop => Self::SymlinkLoop,
        }
    }
}

/// Applies the common P2/P3 open policy to WASI flags without touching the filesystem.
/// It rejects unsupported sync flags and invalid directory mutations, or returns the required open step.
pub(crate) fn decide_agent_open(
    request: AgentOpenRequest,
) -> Result<AgentOpenDecision, AgentOpenPolicyError> {
    if request.unsupported_sync {
        return Err(AgentOpenPolicyError::Unsupported);
    }
    if request.directory && (request.create || request.exclusive || request.truncate) {
        return Err(AgentOpenPolicyError::Invalid);
    }

    let follow = request.follow();
    if request.create || request.truncate {
        let disposition = match (request.create, request.exclusive, request.truncate) {
            (true, true, _) => FileDisposition::CreateExclusive,
            (true, false, true) => FileDisposition::CreateOrTruncate,
            (true, false, false) => FileDisposition::CreateIfMissing,
            (false, _, true) => FileDisposition::TruncateExisting,
            (false, _, false) => unreachable!("non-mutating open handled below"),
        };
        Ok(AgentOpenDecision::Open(OpenOptions::File {
            access: request.access(ObjectKind::File),
            disposition,
            follow,
        }))
    } else if request.directory {
        Ok(AgentOpenDecision::Open(OpenOptions::Existing {
            expected: ObjectKind::Directory,
            access: request.access(ObjectKind::Directory),
            follow,
        }))
    } else {
        Ok(AgentOpenDecision::ObserveAttributes)
    }
}

/// Completes policy for a non-mutating P2/P3 open after agent-filesystem attributes reveal the node kind.
/// Opening an observed symlink without a concrete target kind returns `SymlinkLoop`.
pub(crate) fn decide_agent_existing_open(
    request: AgentOpenRequest,
    observed: ObjectKind,
) -> Result<OpenOptions, AgentOpenPolicyError> {
    if observed == ObjectKind::Symlink {
        Err(AgentOpenPolicyError::SymlinkLoop)
    } else {
        Ok(OpenOptions::Existing {
            expected: observed,
            access: request.access(observed),
            follow: request.follow(),
        })
    }
}

/// The trap for a failure of the agent filesystem that has no P2/P3 error code.
///
/// A revoked filesystem refused the call, so the call did nothing: the agent needs a new
/// filesystem, and its invocation did not fail. Every other failure is one of the call itself, and
/// the retry policy of the invocation counts it.
pub(crate) fn agent_filesystem_trap(error: AgentFilesystemError) -> wasmtime::Error {
    match error {
        AgentFilesystemError::Access(agent_filesystem::AccessError::Revoked) => {
            filesystem_gone().into()
        }
        error => wasmtime::Error::msg(error.to_string()),
    }
}

/// Awaits an admitted agent-filesystem call for a P2/P3 route.
/// Admission failures and asynchronous operation failures are normalized as `AgentFilesystemError`.
pub(crate) async fn run_agent_filesystem_call<T: Send + 'static>(
    call: Result<FilesystemCall<T>, agent_filesystem::AccessError>,
) -> Result<T, AgentFilesystemError> {
    match call {
        Ok(call) => call.await,
        Err(error) => Err(AgentFilesystemError::Access(error)),
    }
}

pub(crate) type FilesystemInterruptSignal =
    std::pin::Pin<Box<dyn std::future::Future<Output = golem_common::model::InterruptKind> + Send>>;

/// Stops guest observation only. Dropping a started FilesystemCall retains its operation and lease
/// under the filesystem owner, so drain can still wait for backend completion.
pub(crate) async fn observe_filesystem_operation<T>(
    interrupt: impl std::future::Future<Output = golem_common::model::InterruptKind>,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, golem_common::model::InterruptKind> {
    tokio::select! { biased; result = operation => Ok(result), kind = interrupt => Err(kind) }
}

/// Submits a P2/P3 file write to `agent_filesystem` and returns its deferred call.
/// Access failures are returned immediately; sandbox, quota, and capacity failures arrive when awaited.
pub(crate) fn route_agent_write(
    generation_handle: &FilesystemGenerationHandle,
    file: &AgentFile,
    placement: WritePlacement,
    bytes: Bytes,
) -> Result<FilesystemCall<WriteResult>, AgentFilesystemError> {
    agent_filesystem::write(generation_handle, file, placement, bytes)
        .map_err(AgentFilesystemError::Access)
}

/// Submits P2/P3 attribute changes to `agent_filesystem` for an open node or path target.
/// Access failures are returned before the deferred call; operation failures arrive when awaited.
pub(crate) fn route_agent_set_attributes(
    generation_handle: &FilesystemGenerationHandle,
    target: Target<'_>,
    changes: AttributeChanges,
) -> Result<FilesystemCall<()>, AgentFilesystemError> {
    agent_filesystem::set_attributes(generation_handle, target, changes)
        .map_err(AgentFilesystemError::Access)
}

/// Submits a P2/P3 data or metadata flush request to `agent_filesystem`.
/// The returned call retains the generation admission needed through sandbox completion.
pub(crate) fn route_agent_flush(
    generation_handle: &FilesystemGenerationHandle,
    node: &OpenNode,
    level: FlushLevel,
) -> Result<FilesystemCall<()>, AgentFilesystemError> {
    agent_filesystem::flush(generation_handle, node, level).map_err(AgentFilesystemError::Access)
}

/// Submits a P2/P3 namespace edit to `agent_filesystem` and returns its deferred call.
/// Callers map immediate access failures and awaited storage failures to their preview's error type.
pub(crate) fn route_agent_namespace_edit(
    generation_handle: &FilesystemGenerationHandle,
    edit: NamespaceEdit,
) -> Result<FilesystemCall<()>, AgentFilesystemError> {
    agent_filesystem::edit_namespace(generation_handle, edit).map_err(AgentFilesystemError::Access)
}

/// Restores durable timestamps through `agent_filesystem` after a P2/P3 replayed stat.
/// Missing timestamps are left unchanged; failures follow the normal deferred attribute-call path.
pub(crate) fn route_replay_timestamp_restoration(
    generation_handle: &FilesystemGenerationHandle,
    target: Target<'_>,
    accessed: Option<std::time::SystemTime>,
    modified: Option<std::time::SystemTime>,
) -> Result<FilesystemCall<()>, AgentFilesystemError> {
    agent_filesystem::restore_times(
        generation_handle,
        target,
        replay_time_changes(accessed, modified),
    )
    .map_err(AgentFilesystemError::Access)
}

/// Builds the agent-filesystem attribute change used by P2/P3 `set-size` calls.
/// Resizing leaves access and modification times unchanged.
pub(crate) fn resize_attribute_changes(size: u64) -> AttributeChanges {
    AttributeChanges::File {
        size,
        times: TimeChanges {
            accessed: TimeChange::Keep,
            modified: TimeChange::Keep,
        },
    }
}

/// Maps the P2/P3 `data_only` flag to the agent-filesystem flush level.
pub(crate) fn flush_level(data_only: bool) -> FlushLevel {
    if data_only {
        FlushLevel::Data
    } else {
        FlushLevel::DataAndMetadata
    }
}

/// Converts durable P2/P3 replay timestamps into agent-filesystem time changes.
/// An absent value means keep the sandbox timestamp rather than clear it.
pub(crate) fn replay_time_changes(
    accessed: Option<std::time::SystemTime>,
    modified: Option<std::time::SystemTime>,
) -> TimeChanges {
    TimeChanges {
        accessed: accessed.map_or(TimeChange::Keep, TimeChange::Set),
        modified: modified.map_or(TimeChange::Keep, TimeChange::Set),
    }
}

/// Advances the offset used by P2/P3 streaming writes while preserving append placement.
/// Offset overflow invalidates the runtime operation instead of wrapping.
pub(crate) fn advance_write_placement(
    placement: WritePlacement,
    written: u64,
) -> Result<WritePlacement, AgentFilesystemError> {
    match placement {
        WritePlacement::At(offset) => offset
            .checked_add(written)
            .map(WritePlacement::At)
            .ok_or(AgentFilesystemError::RuntimeInvalidated),
        WritePlacement::Append => Ok(WritePlacement::Append),
    }
}

/// Opens a P2/P3 path through the shared policy and `agent_filesystem` lifecycle.
/// Existing untyped paths are first queried for their kind; policy and filesystem failures remain distinct.
pub(crate) async fn route_agent_open(
    generation_handle: &FilesystemGenerationHandle,
    target: PathTarget,
    request: AgentOpenRequest,
    mut interrupt: FilesystemInterruptSignal,
) -> Result<Opened, AgentOpenRouteError> {
    if request.write || request.mutate_directory || request.create || request.truncate {
        target.require_mutable().map_err(|error| {
            AgentOpenRouteError::Filesystem(AgentFilesystemError::Access(error))
        })?;
    }
    let options = match decide_agent_open(request)? {
        AgentOpenDecision::Open(options) => options,
        AgentOpenDecision::ObserveAttributes => {
            let attributes = observe_filesystem_operation(
                &mut interrupt,
                generation_handle.call_when_ready(|handle| {
                    agent_filesystem::attributes(handle, Target::Path(&target, request.follow()))
                }),
            )
            .await
            .map_err(AgentOpenRouteError::Interrupted)?
            .map_err(AgentOpenRouteError::Filesystem)?;
            decide_agent_existing_open(request, attributes.kind)?
        }
    };

    observe_filesystem_operation(
        interrupt,
        generation_handle
            .call_when_ready(|handle| agent_filesystem::open(handle, target.clone(), options)),
    )
    .await
    .map_err(AgentOpenRouteError::Interrupted)?
    .map_err(AgentOpenRouteError::Filesystem)
}

/// Computes the stable metadata-hash words shared by P2 and P3 from modification time and size.
/// A missing modification time hashes as zero seconds and nanoseconds.
pub(crate) fn calculate_metadata_hash_parts(modified: Option<(u64, u32)>, size: u64) -> (u64, u64) {
    let mut hasher = MetroHash128::new();

    let (seconds, nanoseconds) = modified.unwrap_or((0, 0));
    hasher.write_u64(seconds);
    hasher.write_u32(nanoseconds);
    hasher.write_u64(size);

    hasher.finish128()
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn guest_paths_are_canonicalized_without_host_paths() {
        assert_eq!(
            canonical_guest_path_from_descriptor_path(Path::new(""), "data/./items/../file")
                .unwrap()
                .as_str(),
            "/data/file"
        );
        assert_eq!(
            canonical_guest_path_from_descriptor_path(Path::new("."), "tmp/value")
                .unwrap()
                .as_str(),
            "/tmp/value"
        );
    }

    #[test]
    fn guest_path_resolution_cannot_escape_descriptor() {
        assert!(
            canonical_guest_path_from_descriptor_path(Path::new(""), "../host-secret").is_err()
        );
        assert!(
            canonical_guest_path_from_descriptor_path(Path::new("data"), "../host-secret").is_err()
        );
        assert!(
            canonical_guest_path_from_descriptor_path(Path::new("data"), "../../host-secret")
                .is_err()
        );
        assert!(
            canonical_guest_path_from_descriptor_path(Path::new("data"), "/host-secret").is_err()
        );
    }
}
