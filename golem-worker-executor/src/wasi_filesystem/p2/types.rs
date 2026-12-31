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

use std::future::Future;
use std::time::Duration;
use std::time::SystemTime;

use bytes::Bytes;
use wasmtime::component::Resource;
use wasmtime_wasi::filesystem::WasiFilesystemView as _;
use wasmtime_wasi::p2::FsError;
use wasmtime_wasi::p2::ReaddirIterator;
use wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime;
use wasmtime_wasi::p2::bindings::filesystem::types::{
    Advice, Descriptor, DescriptorFlags, DescriptorStat, DescriptorType, DirectoryEntry,
    DirectoryEntryStream, Error, ErrorCode, Filesize, Host, HostDescriptor,
    HostDirectoryEntryStream, InputStream, MetadataHashValue, NewTimestamp, OpenFlags,
    OutputStream, PathFlags,
};

use crate::durable_host::authorization::targets::CanonicalGuestPath;
use crate::durable_host::concurrent::ResolvedCall;
use crate::durable_host::{
    DurabilityHost, DurableCallSession, DurableWorkerCtx, EffectHistory, EffectRelease,
    FilesystemOrder, LiveAuthorizationPermit, NotCancellable,
};
use crate::filesystem::sandbox::ViewRefusal;
use crate::services::agent_filesystem::{
    self as agent_filesystem, AccessMode, AttributeChanges, Attributes as AgentAttributes,
    Error as AgentFilesystemError, File as AgentFile, FilesystemGenerationHandle,
    FilesystemStorageError, NamespaceEdit, NewObject, ObjectKind, OpenNode, PathTarget,
    SymlinkTarget, Target as AgentTarget, TimeChange, TimeChanges, WritePlacement, WriteResult,
};
use crate::workerctx::WorkerCtx;
use golem_common::model::card::FilesystemVerb;
use golem_common::model::oplog::host_functions::{
    FilesystemPermissionCheck, FilesystemTypesDescriptorStat, FilesystemTypesDescriptorStatAt,
};
use golem_common::model::oplog::types::{
    FileSystemError, SerializableDateTime, SerializableFileKind, SerializableFileStat,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestFileSystemPath, HostResponseFileSystemStat,
    HostResponsePermissionCheck, OplogIndex,
};

use crate::durable_host::runtime_image::codec::Decline;
use crate::wasi_filesystem::recipe::{
    DescriptorRecord, DirectoryEntryStreamSize, record_descriptor, recreate_descriptor,
};
use crate::wasi_filesystem::{
    AgentDescriptor, AgentOpenRequest, AgentOpenRouteError, FilesystemInterruptSignal,
    advance_write_placement, agent_descriptor_guest_path, agent_filesystem_trap, agent_path_target,
    calculate_metadata_hash_parts, delete_agent_descriptor, flush_level, get_agent_descriptor,
    live_permission_decision, observe_filesystem_operation, permission_check_request,
    push_agent_descriptor, resize_attribute_changes, route_agent_flush, route_agent_namespace_edit,
    route_agent_open, route_agent_set_attributes, route_agent_write,
    route_replay_timestamp_restoration, run_agent_filesystem_call,
};

async fn observe_p2_filesystem<T>(
    interrupt: FilesystemInterruptSignal,
    operation: impl Future<Output = Result<T, FsError>>,
) -> Result<T, FsError> {
    observe_filesystem_operation(interrupt, operation)
        .await
        .map_err(FsError::trap)?
}

fn p2_descriptor_guest_path(
    descriptor: &AgentDescriptor,
    relative: &str,
) -> Result<CanonicalGuestPath, FsError> {
    agent_descriptor_guest_path(descriptor, relative)
        .map_err(|_| FsError::from(ErrorCode::NotPermitted))
}

/// Gives the path of `guest_path` relative to the root of the agent filesystem.
fn p2_root_relative_path(guest_path: &CanonicalGuestPath) -> std::path::PathBuf {
    std::path::PathBuf::from(guest_path.as_str().strip_prefix('/').unwrap_or_default())
}

/// Runs the check of `agent_filesystem::is_immutable_initial_file`: `true` when the stat reads
/// Golem's read-only initial file, so its volatile timestamps can be removed without an oplog
/// entry. A failure of the check traps, as a failure of the stat of the fast path does, because a
/// guest error that the oplog does not record could differ in a replay.
async fn p2_is_immutable_initial_file(
    check: Result<Option<agent_filesystem::FilesystemCall<bool>>, agent_filesystem::AccessError>,
) -> Result<bool, FsError> {
    match check.map_err(|error| p2_agent_error(AgentFilesystemError::Access(error)))? {
        None => Ok(false),
        Some(call) => call.await.map_err(|error| {
            FsError::trap(wasmtime::Error::msg(format!(
                "immutable initial-file check failed: {error}"
            )))
        }),
    }
}

async fn p2_stable_initial_file_stat(
    interrupt: FilesystemInterruptSignal,
    call: Result<impl Future<Output = Result<AgentAttributes, AgentFilesystemError>>, FsError>,
) -> Result<DescriptorStat, FsError> {
    let stat = match call {
        Ok(call) => observe_filesystem_operation(interrupt, call)
            .await
            .map_err(FsError::trap)?
            .map_err(p2_agent_error),
        Err(error) => Err(error),
    };
    let mut stat = stat
        .and_then(p2_agent_stat)
        .map_err(|error| match error.downcast() {
            Ok(code) => FsError::trap(wasmtime::Error::msg(format!(
                "immutable initial-file stat failed: {code}"
            ))),
            Err(trap) => FsError::trap(trap),
        })?;
    stat.data_access_timestamp = None;
    stat.data_modification_timestamp = None;
    Ok(stat)
}

/// Checks the filesystem permissions of a protected guest import in a durable call, so that
/// replay returns the recorded decision instead of checking again.
/// The permission of a Preview 2 operation to run its filesystem effects, and their place in the
/// agent's filesystem order: the effects are the ordering points of the permission check's
/// `Start`, numbered from 0. A Preview 2 call holds the Store until it returns, so an effect waits
/// only for its place in the order.
pub struct P2Permit {
    _authorization: Option<LiveAuthorizationPermit>,
    order: FilesystemOrder,
    anchor: OplogIndex,
    history: EffectHistory,
}

impl P2Permit {
    /// Runs `effect` at the ordering point `point` of the operation.
    pub async fn run<T: Send + 'static>(
        &self,
        point: u64,
        effect: impl Future<Output = Result<T, FsError>> + Send + 'static,
    ) -> Result<T, FsError> {
        self.order
            .clone()
            .run(self.anchor, point, self.history, effect)
            .await
            .map_err(|error| FsError::trap(wasmtime::Error::from(error)))?
    }
}

/// Checks the filesystem permissions of `requests` in a durable call. An allowed operation gets
/// the permit that runs its effects.
async fn authorize_paths<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
) -> Result<P2Permit, FsError> {
    let begun = DurableCallSession::<FilesystemPermissionCheck, NotCancellable>::begin(
        ctx,
        DurableFunctionType::ReadLocal,
    )
    .await
    .map_err(FsError::trap)?;
    let request = permission_check_request(requests);
    let (handle, authorization) = match begun.resolve(ctx).await.map_err(FsError::trap)? {
        ResolvedCall::Live(begun) => {
            match live_permission_decision(ctx, requests)
                .await
                .map_err(FsError::trap)?
            {
                Ok(decision) => (
                    begun
                        .start_live(ctx, request)
                        .await
                        .map_err(FsError::trap)?,
                    Some(decision),
                ),
                Err(denial) => {
                    begun
                        .start_live_denied(ctx, request, denial)
                        .await
                        .map_err(|error| FsError::trap(wasmtime::Error::from_anyhow(error)))?;
                    return Err(ErrorCode::NotPermitted.into());
                }
            }
        }
        ResolvedCall::Replay(handle) => (handle, None),
    };
    let anchor = handle.start_index();
    let history = match (handle.is_live(), handle.is_persisted()) {
        (true, true) => EffectHistory::Live,
        (true, false) => EffectHistory::Unpersisted,
        (false, _) => EffectHistory::Recorded,
    };
    let response = handle
        .run(ctx, async |_| -> wasmtime::Result<_> {
            Ok(HostResponsePermissionCheck { result: Ok(()) })
        })
        .await
        .map_err(FsError::trap)?;
    match response.result {
        Ok(()) => Ok(P2Permit {
            _authorization: authorization,
            order: ctx.filesystem_order(EffectRelease::InStoreHoldingCall),
            anchor,
            history,
        }),
        Err(_) => Err(ErrorCode::NotPermitted.into()),
    }
}

/// Runs the local stat of a `stat` or `stat-at` in its live action, as the durable call records
/// it: all of the stat, so a replay gives the guest the recorded stat whatever the filesystem holds
/// when it replays. A trap is no result of the stat, so it leaves the durable call without a terminal
/// and a recovery runs the stat again.
async fn p2_local_stat(
    interrupt: FilesystemInterruptSignal,
    call: Result<agent_filesystem::FilesystemCall<AgentAttributes>, FsError>,
) -> wasmtime::Result<Result<SerializableFileStat, ErrorCode>> {
    let stat = match call {
        Ok(call) => observe_filesystem_operation(interrupt, call)
            .await
            .map_err(wasmtime::Error::from)?
            .map_err(p2_agent_error),
        Err(error) => Err(error),
    };
    match stat.and_then(p2_recorded_stat) {
        Ok(stat) => Ok(Ok(stat)),
        Err(error) => error.downcast().map(Err),
    }
}

fn p2_recorded_stat(attributes: AgentAttributes) -> Result<SerializableFileStat, FsError> {
    Ok(SerializableFileStat {
        kind: match attributes.kind {
            ObjectKind::File => SerializableFileKind::RegularFile,
            ObjectKind::Directory => SerializableFileKind::Directory,
            ObjectKind::Symlink => SerializableFileKind::SymbolicLink,
        },
        link_count: attributes.link_count,
        size: attributes.size,
        data_access_timestamp: attributes
            .accessed
            .map(p2_agent_datetime)
            .transpose()?
            .map(crate::wasi_oplog::time::record_datetime),
        data_modification_timestamp: attributes
            .modified
            .map(p2_agent_datetime)
            .transpose()?
            .map(crate::wasi_oplog::time::record_datetime),
    })
}

/// Gives the recorded stat to the guest. A replayed stat (`restore_times` is given) first
/// restores the recorded timestamps on the node, so the filesystem after the replay has the times
/// that the live run observed. A live stat changes nothing on the node: it runs beside the file
/// effects of other invocations, which a write of the node's times would race with.
async fn p2_recorded_stat_result<R: Future<Output = Result<(), FsError>>>(
    result: Result<SerializableFileStat, FileSystemError>,
    restore_times: Option<
        impl FnOnce(Option<SystemTime>, Option<SystemTime>) -> Result<R, FsError>,
    >,
) -> Result<DescriptorStat, FsError> {
    let stat = result.map_err(crate::wasi_oplog::filesystem::replay_fs_error)?;
    if let Some(restore_times) = restore_times {
        let accessed = stat
            .data_access_timestamp
            .clone()
            .map(<SerializableDateTime as Into<SystemTime>>::into);
        let modified = stat
            .data_modification_timestamp
            .clone()
            .map(<SerializableDateTime as Into<SystemTime>>::into);
        restore_times(accessed, modified)?.await?;
    }
    Ok(DescriptorStat {
        type_: match stat.kind {
            SerializableFileKind::RegularFile => DescriptorType::RegularFile,
            SerializableFileKind::Directory => DescriptorType::Directory,
            SerializableFileKind::SymbolicLink => DescriptorType::SymbolicLink,
        },
        link_count: stat.link_count,
        size: stat.size,
        data_access_timestamp: stat
            .data_access_timestamp
            .map(crate::wasi_oplog::time::replay_datetime),
        data_modification_timestamp: stat
            .data_modification_timestamp
            .map(crate::wasi_oplog::time::replay_datetime),
        status_change_timestamp: None,
    })
}

fn p2_agent_storage_error(error: FilesystemStorageError) -> FsError {
    if error.is_sandbox_escape() {
        return ErrorCode::Access.into();
    }
    if let Some(refusal) = error.view_refusal() {
        return match refusal {
            ViewRefusal::ReadOnly => ErrorCode::ReadOnly,
            ViewRefusal::Busy => ErrorCode::Busy,
            ViewRefusal::LeavesScratch => ErrorCode::NotPermitted,
        }
        .into();
    }
    match error.io_error() {
        // The sandbox gives these kinds without an errno too, and `ErrorCode::from` needs one.
        Some(error) => match error.kind() {
            std::io::ErrorKind::CrossesDevices => ErrorCode::CrossDevice,
            std::io::ErrorKind::NotADirectory => ErrorCode::NotDirectory,
            std::io::ErrorKind::IsADirectory => ErrorCode::IsDirectory,
            std::io::ErrorKind::InvalidFilename if error.raw_os_error().is_none() => {
                ErrorCode::NameTooLong
            }
            _ => ErrorCode::from(error),
        }
        .into(),
        None => FsError::trap(wasmtime::Error::msg(error.to_string())),
    }
}

/// Converts a shared agent-filesystem failure into the P2 filesystem error contract.
/// Expected access, quota, capacity, and sandbox I/O failures become error codes; internal lifecycle failures trap.
pub(in crate::wasi_filesystem) fn p2_agent_error(error: AgentFilesystemError) -> FsError {
    match error {
        AgentFilesystemError::Access(agent_filesystem::AccessError::NotPermitted) => {
            ErrorCode::NotPermitted.into()
        }
        AgentFilesystemError::Access(agent_filesystem::AccessError::ReadOnly) => {
            ErrorCode::ReadOnly.into()
        }
        AgentFilesystemError::Access(agent_filesystem::AccessError::NotAFile) => {
            ErrorCode::BadDescriptor.into()
        }
        AgentFilesystemError::Sandbox(error) => p2_agent_storage_error(error),
        AgentFilesystemError::AgentQuota(_) => ErrorCode::Quota.into(),
        AgentFilesystemError::PhysicalCapacity(_) => ErrorCode::InsufficientSpace.into(),
        // An install of initial files is not a call of the guest, so a conflict and an
        // unavailable or refused initial-file source cannot reach a guest descriptor. It traps with the other internal lifecycle failures.
        error @ (AgentFilesystemError::Access(_)
        | AgentFilesystemError::Baseline(_)
        | AgentFilesystemError::InitialFileConflict(_)
        | AgentFilesystemError::InitialFileUnavailable(_)
        | AgentFilesystemError::InitialFileFailed(_)
        | AgentFilesystemError::InitialFileRefused { .. }
        | AgentFilesystemError::RuntimeInvalidated) => FsError::trap(agent_filesystem_trap(error)),
    }
}

/// Converts shared open-policy and agent-filesystem failures into P2 open errors.
pub(in crate::wasi_filesystem) fn p2_agent_open_error(error: AgentOpenRouteError) -> FsError {
    match error {
        AgentOpenRouteError::Invalid => ErrorCode::Invalid.into(),
        AgentOpenRouteError::Unsupported => ErrorCode::Unsupported.into(),
        AgentOpenRouteError::SymlinkLoop => ErrorCode::Loop.into(),
        AgentOpenRouteError::Filesystem(error) => p2_agent_error(error),
        AgentOpenRouteError::Interrupted(kind) => FsError::trap(kind),
    }
}

/// Maps agent-filesystem hard-link admission failures to P2 errors.
/// Linking across filesystem generations reports `CrossDevice`; other failures use the common P2 mapping.
pub(in crate::wasi_filesystem) fn p2_link_access_error(
    error: agent_filesystem::AccessError,
) -> FsError {
    match error {
        agent_filesystem::AccessError::WrongGeneration => ErrorCode::CrossDevice.into(),
        error => p2_agent_error(AgentFilesystemError::Access(error)),
    }
}

fn p2_agent_datetime(time: SystemTime) -> Result<Datetime, FsError> {
    let duration = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| FsError::from(ErrorCode::Overflow))?;
    Ok(Datetime {
        seconds: duration.as_secs(),
        nanoseconds: duration.subsec_nanos(),
    })
}

fn p2_agent_descriptor_type(kind: ObjectKind) -> DescriptorType {
    match kind {
        ObjectKind::File => DescriptorType::RegularFile,
        ObjectKind::Directory => DescriptorType::Directory,
        ObjectKind::Symlink => DescriptorType::SymbolicLink,
    }
}

/// Converts agent-filesystem attributes into a P2 descriptor stat.
/// Unrepresentable pre-epoch timestamps return `Overflow`, and status-change time is unavailable.
pub(in crate::wasi_filesystem) fn p2_agent_stat(
    attributes: AgentAttributes,
) -> Result<DescriptorStat, FsError> {
    Ok(DescriptorStat {
        type_: p2_agent_descriptor_type(attributes.kind),
        link_count: attributes.link_count,
        size: attributes.size,
        data_access_timestamp: attributes.accessed.map(p2_agent_datetime).transpose()?,
        data_modification_timestamp: attributes.modified.map(p2_agent_datetime).transpose()?,
        status_change_timestamp: None,
    })
}

/// Translates P2 path, open, and descriptor flags into the shared agent-filesystem open request.
/// Unsupported P2 integrity-sync flags are retained for common policy rejection.
pub(in crate::wasi_filesystem) fn p2_agent_open_request(
    path_flags: PathFlags,
    open_flags: OpenFlags,
    descriptor_flags: DescriptorFlags,
) -> AgentOpenRequest {
    AgentOpenRequest {
        create: open_flags.contains(OpenFlags::CREATE),
        directory: open_flags.contains(OpenFlags::DIRECTORY),
        exclusive: open_flags.contains(OpenFlags::EXCLUSIVE),
        truncate: open_flags.contains(OpenFlags::TRUNCATE),
        follow: path_flags.contains(PathFlags::SYMLINK_FOLLOW),
        read: descriptor_flags.contains(DescriptorFlags::READ),
        write: descriptor_flags.contains(DescriptorFlags::WRITE),
        mutate_directory: descriptor_flags.contains(DescriptorFlags::MUTATE_DIRECTORY),
        unsupported_sync: descriptor_flags.intersects(
            DescriptorFlags::FILE_INTEGRITY_SYNC
                | DescriptorFlags::DATA_INTEGRITY_SYNC
                | DescriptorFlags::REQUESTED_WRITE_SYNC,
        ),
    }
}

/// Handles a P2 `open-at` request through the shared agent-filesystem open policy and lifecycle.
/// It returns an opened node for the host method to place in the resource table, with failures mapped to P2.
pub(crate) async fn route_open(
    generation_handle: &FilesystemGenerationHandle,
    target: PathTarget,
    path_flags: PathFlags,
    open_flags: OpenFlags,
    descriptor_flags: DescriptorFlags,
    interrupt: FilesystemInterruptSignal,
) -> Result<agent_filesystem::Opened, FsError> {
    route_agent_open(
        generation_handle,
        target,
        p2_agent_open_request(path_flags, open_flags, descriptor_flags),
        interrupt,
    )
    .await
    .map_err(p2_agent_open_error)
}

/// Resolves a P2 `readlink-at` target through `agent_filesystem`.
/// A target that cannot be represented as a Rust `String` returns `IllegalByteSequence`.
pub(crate) async fn route_symlink_target(
    generation_handle: &FilesystemGenerationHandle,
    target: PathTarget,
) -> Result<String, FsError> {
    let target =
        run_agent_filesystem_call(agent_filesystem::symlink_target(generation_handle, target))
            .await
            .map_err(p2_agent_error)?;
    target
        .0
        .into_os_string()
        .into_string()
        .map_err(|_| ErrorCode::IllegalByteSequence.into())
}

async fn route_namespace_edit(
    generation_handle: &FilesystemGenerationHandle,
    edit: NamespaceEdit,
) -> Result<(), FsError> {
    let call = route_agent_namespace_edit(generation_handle, edit).map_err(p2_agent_error)?;
    call.await.map_err(p2_agent_error)
}

/// Creates a directory for P2 by submitting an agent-filesystem namespace insertion.
pub(crate) async fn route_create_directory(
    generation_handle: &FilesystemGenerationHandle,
    destination: PathTarget,
) -> Result<(), FsError> {
    route_namespace_edit(
        generation_handle,
        NamespaceEdit::Insert {
            destination,
            object: NewObject::Directory,
        },
    )
    .await
}

/// Creates a symlink for P2 by submitting its destination and raw target to `agent_filesystem`.
pub(crate) async fn route_create_symlink(
    generation_handle: &FilesystemGenerationHandle,
    destination: PathTarget,
    target: impl Into<std::path::PathBuf>,
) -> Result<(), FsError> {
    route_namespace_edit(
        generation_handle,
        NamespaceEdit::Insert {
            destination,
            object: NewObject::Symlink(SymlinkTarget(target.into())),
        },
    )
    .await
}

/// Creates a P2 hard link through the agent-filesystem namespace editor.
/// Following the source symlink is invalid, and cross-generation links report `CrossDevice`.
pub(crate) async fn route_hard_link(
    generation_handle: &FilesystemGenerationHandle,
    source: PathTarget,
    source_flags: PathFlags,
    destination: PathTarget,
) -> Result<(), FsError> {
    if source_flags.contains(PathFlags::SYMLINK_FOLLOW) {
        return Err(ErrorCode::Invalid.into());
    }
    let call = match route_agent_namespace_edit(
        generation_handle,
        NamespaceEdit::Link {
            source,
            destination,
        },
    ) {
        Err(AgentFilesystemError::Access(error)) => return Err(p2_link_access_error(error)),
        result => result.map_err(p2_agent_error)?,
    };
    call.await.map_err(p2_agent_error)
}

/// Renames a P2 path through an agent-filesystem namespace move.
pub(crate) async fn route_rename(
    generation_handle: &FilesystemGenerationHandle,
    source: PathTarget,
    destination: PathTarget,
) -> Result<(), FsError> {
    route_namespace_edit(
        generation_handle,
        NamespaceEdit::Move {
            source,
            destination,
        },
    )
    .await
}

/// Removes a P2 directory through `agent_filesystem`, requiring the target to be a directory.
pub(crate) async fn route_remove_directory(
    generation_handle: &FilesystemGenerationHandle,
    target: PathTarget,
) -> Result<(), FsError> {
    route_namespace_edit(
        generation_handle,
        NamespaceEdit::Remove {
            target,
            expected: ObjectKind::Directory,
        },
    )
    .await
}

/// Unlinks a P2 path through `agent_filesystem` while enforcing the caller's expected object kind.
pub(crate) async fn route_unlink(
    generation_handle: &FilesystemGenerationHandle,
    target: PathTarget,
    expected: ObjectKind,
) -> Result<(), FsError> {
    route_namespace_edit(
        generation_handle,
        NamespaceEdit::Remove { target, expected },
    )
    .await
}

/// Starts a positioned P2 write through `agent_filesystem`.
/// Immediate admission errors are returned now; the future reports bytes written or the final P2 error.
pub(crate) fn route_write(
    generation_handle: &FilesystemGenerationHandle,
    file: &AgentFile,
    offset: Filesize,
    bytes: Bytes,
) -> Result<impl Future<Output = Result<Filesize, FsError>> + Send + 'static + use<>, FsError> {
    let call = route_agent_write(generation_handle, file, WritePlacement::At(offset), bytes)
        .map_err(p2_agent_error)?;
    Ok(async move { p2_agent_write_result(call.await, WritePlacement::At(offset)).map(|v| v.0) })
}

/// Starts a P2 file resize through the agent-filesystem attribute route.
/// The returned future owns the admitted call and reports its final P2 result.
pub(crate) fn route_set_size(
    generation_handle: &FilesystemGenerationHandle,
    node: &OpenNode,
    size: Filesize,
) -> Result<impl Future<Output = Result<(), FsError>> + Send + 'static + use<>, FsError> {
    let call = route_agent_set_attributes(
        generation_handle,
        AgentTarget::Open(node),
        resize_attribute_changes(size),
    )
    .map_err(p2_agent_error)?;
    Ok(async move { call.await.map_err(p2_agent_error) })
}

/// Starts a P2 timestamp update for an open descriptor or path through `agent_filesystem`.
/// Invalid timestamps fail before submission; the returned future reports operation failures.
pub(crate) fn route_set_times(
    generation_handle: &FilesystemGenerationHandle,
    target: AgentTarget<'_>,
    accessed: NewTimestamp,
    modified: NewTimestamp,
) -> Result<impl Future<Output = Result<(), FsError>> + Send + 'static + use<>, FsError> {
    let changes = p2_time_changes(accessed, modified)?;
    let call =
        route_agent_set_attributes(generation_handle, target, AttributeChanges::Times(changes))
            .map_err(p2_agent_error)?;
    Ok(async move { call.await.map_err(p2_agent_error) })
}

/// Starts a P2 descriptor flush through `agent_filesystem`.
/// `data_only` selects a data-only flush rather than a data-and-metadata flush.
pub(crate) fn route_flush(
    generation_handle: &FilesystemGenerationHandle,
    node: &OpenNode,
    data_only: bool,
) -> Result<impl Future<Output = Result<(), FsError>> + Send + 'static + use<>, FsError> {
    let call = route_agent_flush(generation_handle, node, flush_level(data_only))
        .map_err(p2_agent_error)?;
    Ok(async move { call.await.map_err(p2_agent_error) })
}

/// Starts agent-filesystem timestamp restoration for a replayed P2 stat result.
/// Absent durable timestamps leave the corresponding sandbox values unchanged.
pub(crate) fn route_replay_times(
    generation_handle: &FilesystemGenerationHandle,
    target: AgentTarget<'_>,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
) -> Result<impl Future<Output = Result<(), FsError>> + Send + 'static + use<>, FsError> {
    let call = route_replay_timestamp_restoration(generation_handle, target, accessed, modified)
        .map_err(p2_agent_error)?;
    Ok(async move { call.await.map_err(p2_agent_error) })
}

/// Starts one P2 output-stream write chunk through `agent_filesystem`.
/// Completion returns bytes written and the next placement, preserving append mode and detecting offset overflow.
pub(crate) fn route_output_stream_chunk(
    generation_handle: &FilesystemGenerationHandle,
    file: &AgentFile,
    placement: WritePlacement,
    bytes: Bytes,
) -> Result<
    impl Future<Output = Result<(Filesize, WritePlacement), FsError>> + Send + 'static + use<>,
    FsError,
> {
    let call =
        route_agent_write(generation_handle, file, placement, bytes).map_err(p2_agent_error)?;
    Ok(async move { p2_agent_write_result(call.await, placement) })
}

/// Converts an agent-filesystem write completion into P2 progress and the next stream placement.
/// Filesystem failures use P2 codes, while positioned-offset overflow follows the internal-error mapping.
pub(in crate::wasi_filesystem) fn p2_agent_write_result(
    result: Result<WriteResult, AgentFilesystemError>,
    placement: WritePlacement,
) -> Result<(Filesize, WritePlacement), FsError> {
    let result = result.map_err(p2_agent_error)?;
    let next = advance_write_placement(placement, result.written).map_err(p2_agent_error)?;
    Ok((result.written, next))
}

fn p2_agent_descriptor<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    descriptor: &Resource<Descriptor>,
) -> Result<AgentDescriptor, FsError> {
    Ok(get_agent_descriptor(ctx, descriptor)?)
}

fn p2_agent_path_target(
    descriptor: &AgentDescriptor,
    path: impl Into<std::path::PathBuf>,
) -> Result<PathTarget, FsError> {
    agent_path_target(descriptor, path).ok_or_else(|| ErrorCode::NotDirectory.into())
}

fn p2_agent_flags(descriptor: &AgentDescriptor) -> Result<DescriptorFlags, FsError> {
    let (kind, mode) = descriptor.with_node(|node| (node.kind(), node.access()));
    let mut flags = DescriptorFlags::empty();
    if matches!(
        mode,
        AccessMode::Read | AccessMode::ReadAndSetTimes | AccessMode::ReadWrite
    ) {
        flags |= DescriptorFlags::READ;
    }
    if matches!(mode, AccessMode::Write | AccessMode::ReadWrite) {
        flags |= if kind == ObjectKind::Directory {
            DescriptorFlags::MUTATE_DIRECTORY
        } else {
            DescriptorFlags::WRITE
        };
    }
    Ok(flags)
}

/// The most bytes that one read of a file stream reads.
const FILE_STREAM_READ_LIMIT: usize = 64 * 1024;

/// The write budget that `check-write` reports for an open file stream.
const FILE_STREAM_WRITE_BUDGET: u64 = 1024 * 1024;

/// Whether a file stream can still read or write. A stream ends at the end of its file, at its
/// first failed operation, or when it is closed.
enum FileStreamState {
    Open,
    Ended,
}

/// The ordered effects of a file stream: each read or write is the next ordering point of the
/// stream's open call, so replay runs the stream's effects at the places in the filesystem order
/// where they ran live.
struct FileStreamEffects {
    permit: P2Permit,
    next_point: u64,
}

impl FileStreamEffects {
    async fn run<T: Send + 'static>(
        &mut self,
        effect: impl Future<Output = Result<T, FsError>> + Send + 'static,
    ) -> Result<T, FsError> {
        let point = self.next_point;
        self.next_point += 1;
        self.permit.run(point, effect).await
    }
}

/// What one operation of a file stream runs with: the Store's filesystem generation handle at the
/// operation, and the operation's interrupt signal. A stream takes the handle at each operation,
/// not at its open: replay can hand the stream over to live work, which replaces the handle.
pub struct FileStreamOperation {
    generation_handle: FilesystemGenerationHandle,
    interrupt: FilesystemInterruptSignal,
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// What the next operation of a file stream runs with.
    pub fn file_stream_operation(&self) -> FileStreamOperation {
        FileStreamOperation {
            generation_handle: self.filesystem_generation_handle(),
            interrupt: self.create_interrupt_signal(),
        }
    }
}

/// The input stream of a `read-via-stream`. A read runs in the host call that asks for it, so its
/// bytes depend only on the filesystem at its ordering point; its pollable is ready at once.
pub struct FileInputStream {
    descriptor: AgentDescriptor,
    offset: u64,
    state: FileStreamState,
    effects: FileStreamEffects,
}

impl FileInputStream {
    /// Reads at most `len` bytes. An empty read reports the end of the file as `closed`.
    pub async fn read(
        &mut self,
        len: u64,
        operation: FileStreamOperation,
    ) -> wasmtime_wasi::p2::StreamResult<Bytes> {
        let FileStreamOperation {
            generation_handle,
            interrupt,
        } = operation;
        if let FileStreamState::Ended = self.state {
            return Err(wasmtime_wasi::p2::StreamError::Closed);
        }
        if len == 0 {
            return Ok(Bytes::new());
        }
        let length = usize::try_from(len)
            .unwrap_or(usize::MAX)
            .min(FILE_STREAM_READ_LIMIT);
        let range = agent_filesystem::ReadRange {
            offset: self.offset,
            length,
        };
        let read = self
            .descriptor
            .with_node(|node| match node {
                OpenNode::File(file) => {
                    agent_filesystem::read_file(&generation_handle, file, range)
                        .map_err(|error| p2_agent_error(AgentFilesystemError::Access(error)))
                }
                OpenNode::Directory(_) => Err(ErrorCode::BadDescriptor.into()),
            })
            .map(|call| {
                observe_p2_filesystem(interrupt, async move { call.await.map_err(p2_agent_error) })
            });
        let result = match read {
            Ok(read) => self.effects.run(read).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(bytes) if bytes.is_empty() => {
                self.state = FileStreamState::Ended;
                Err(wasmtime_wasi::p2::StreamError::Closed)
            }
            Ok(bytes) => {
                self.offset = self.offset.saturating_add(bytes.len() as u64);
                Ok(bytes)
            }
            Err(error) => Err(self.fail(error)),
        }
    }

    /// Skips at most `len` bytes by reading them.
    pub async fn skip(
        &mut self,
        len: u64,
        operation: FileStreamOperation,
    ) -> wasmtime_wasi::p2::StreamResult<u64> {
        self.read(len, operation)
            .await
            .map(|bytes| bytes.len() as u64)
    }

    fn fail(&mut self, error: FsError) -> wasmtime_wasi::p2::StreamError {
        let error = p2_stream_error(error);
        if let wasmtime_wasi::p2::StreamError::LastOperationFailed(_) = error {
            self.state = FileStreamState::Ended;
        }
        error
    }
}

/// The output stream of a `write-via-stream` or an `append-via-stream`. A write runs in the host
/// call that asks for it, so it has ended when the call returns; the stream is always ready for
/// the next write and its pollable is ready at once.
pub struct FileOutputStream {
    descriptor: AgentDescriptor,
    placement: WritePlacement,
    state: FileStreamState,
    effects: FileStreamEffects,
}

impl FileOutputStream {
    pub fn check_write(&self) -> wasmtime_wasi::p2::StreamResult<u64> {
        match self.state {
            FileStreamState::Open => Ok(FILE_STREAM_WRITE_BUDGET),
            FileStreamState::Ended => Err(wasmtime_wasi::p2::StreamError::Closed),
        }
    }

    /// Flushes nothing: every write has ended when its call returns.
    pub fn flush(&self) -> wasmtime_wasi::p2::StreamResult<()> {
        self.check_write().map(|_| ())
    }

    pub async fn write(
        &mut self,
        bytes: Bytes,
        operation: FileStreamOperation,
    ) -> wasmtime_wasi::p2::StreamResult<()> {
        let FileStreamOperation {
            generation_handle,
            interrupt,
        } = operation;
        self.check_write()?;
        if bytes.is_empty() {
            return Ok(());
        }
        let placement = self.placement;
        let write = self
            .descriptor
            .with_node(|node| match node {
                OpenNode::File(file) => {
                    route_output_stream_chunk(&generation_handle, file, placement, bytes)
                }
                OpenNode::Directory(_) => Err(ErrorCode::BadDescriptor.into()),
            })
            .map(|write| observe_p2_filesystem(interrupt, write));
        let result = match write {
            Ok(write) => self.effects.run(write).await,
            Err(error) => Err(error),
        };
        match result {
            Ok((_, next)) => {
                self.placement = next;
                Ok(())
            }
            Err(error) => {
                let error = p2_stream_error(error);
                if let wasmtime_wasi::p2::StreamError::LastOperationFailed(_) = error {
                    self.state = FileStreamState::Ended;
                }
                Err(error)
            }
        }
    }
}

/// What a file stream is, for its recreation: its file, where it reads or writes next, and the
/// permission check whose ordering points its effects take.
#[derive(desert_rust::BinaryCodec)]
struct FileStreamRecord {
    descriptor: DescriptorRecord,
    ended: bool,
    anchor: OplogIndex,
    next_point: u64,
}

#[derive(desert_rust::BinaryCodec)]
pub(crate) struct FileInputStreamRecord {
    stream: FileStreamRecord,
    offset: u64,
}

#[derive(desert_rust::BinaryCodec)]
pub(crate) struct FileOutputStreamRecord {
    stream: FileStreamRecord,
    /// The offset of the next write, or `None` when the stream appends.
    offset: Option<u64>,
}

/// The parts of a file stream that its record keeps.
struct FileStreamParts {
    descriptor: AgentDescriptor,
    ended: bool,
    anchor: OplogIndex,
    history: EffectHistory,
    next_point: u64,
}

impl FileStreamParts {
    fn of(
        descriptor: &AgentDescriptor,
        state: &FileStreamState,
        effects: &FileStreamEffects,
    ) -> Self {
        Self {
            descriptor: descriptor.clone(),
            ended: matches!(state, FileStreamState::Ended),
            anchor: effects.permit.anchor,
            history: effects.permit.history,
            next_point: effects.next_point,
        }
    }

    async fn record<Ctx: WorkerCtx>(
        self,
        ctx: &DurableWorkerCtx<Ctx>,
    ) -> Result<FileStreamRecord, Decline> {
        if let EffectHistory::Unpersisted = self.history {
            return Err(Decline(
                "the file stream was opened while durability did not record".to_string(),
            ));
        }
        Ok(FileStreamRecord {
            descriptor: record_descriptor(ctx, &self.descriptor).await?,
            ended: self.ended,
            anchor: self.anchor,
            next_point: self.next_point,
        })
    }
}

/// The descriptor, state and effects of a recreated file stream. Replay checks the permission
/// again from its recorded `Start`, so the stream's effects take recorded ordering points while
/// there are any, and live ones after them.
async fn recreate_file_stream<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    record: FileStreamRecord,
) -> Result<(AgentDescriptor, FileStreamState, FileStreamEffects), String> {
    let descriptor = recreate_descriptor(ctx, &record.descriptor).await?;
    let state = if record.ended {
        FileStreamState::Ended
    } else {
        FileStreamState::Open
    };
    let effects = FileStreamEffects {
        permit: P2Permit {
            _authorization: None,
            order: ctx.filesystem_order(EffectRelease::InStoreHoldingCall),
            anchor: record.anchor,
            history: EffectHistory::Recorded,
        },
        next_point: record.next_point,
    };
    Ok((descriptor, state, effects))
}

/// Records the file input stream at `rep`.
pub(crate) async fn record_file_input_stream<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    rep: u32,
) -> Result<FileInputStreamRecord, Decline> {
    let (parts, offset) = {
        let stream = ctx
            .registered_file_input_stream(rep)
            .ok_or_else(|| Decline("the file input stream is gone".to_string()))?;
        (
            FileStreamParts::of(&stream.descriptor, &stream.state, &stream.effects),
            stream.offset,
        )
    };
    Ok(FileInputStreamRecord {
        stream: parts.record(ctx).await?,
        offset,
    })
}

/// Records the file output stream at `rep`.
pub(crate) async fn record_file_output_stream<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    rep: u32,
) -> Result<FileOutputStreamRecord, Decline> {
    let (parts, placement) = {
        let stream = ctx
            .registered_file_output_stream(rep)
            .ok_or_else(|| Decline("the file output stream is gone".to_string()))?;
        (
            FileStreamParts::of(&stream.descriptor, &stream.state, &stream.effects),
            stream.placement,
        )
    };
    Ok(FileOutputStreamRecord {
        stream: parts.record(ctx).await?,
        offset: match placement {
            WritePlacement::At(offset) => Some(offset),
            WritePlacement::Append => None,
        },
    })
}

/// Recreates a file input stream from `record` and returns the rep of its resource.
pub(crate) async fn recreate_file_input_stream<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    record: FileInputStreamRecord,
) -> Result<u32, String> {
    let (descriptor, state, effects) = recreate_file_stream(ctx, record.stream).await?;
    let resource: wasmtime_wasi::p2::DynInputStream = Box::new(FileStreamResource);
    let resource = ctx
        .table()
        .push(resource)
        .map_err(|error| error.to_string())?;
    ctx.register_filesystem_input_stream(
        resource.rep(),
        FileInputStream {
            descriptor,
            offset: record.offset,
            state,
            effects,
        },
    );
    Ok(resource.rep())
}

/// Recreates a file output stream from `record` and returns the rep of its resource.
pub(crate) async fn recreate_file_output_stream<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    record: FileOutputStreamRecord,
) -> Result<u32, String> {
    let (descriptor, state, effects) = recreate_file_stream(ctx, record.stream).await?;
    let resource: wasmtime_wasi::p2::DynOutputStream = Box::new(FileStreamResource);
    let resource = ctx
        .table()
        .push(resource)
        .map_err(|error| error.to_string())?;
    ctx.register_filesystem_output_stream(
        resource.rep(),
        FileOutputStream {
            descriptor,
            placement: match record.offset {
                Some(offset) => WritePlacement::At(offset),
                None => WritePlacement::Append,
            },
            state,
            effects,
        },
    );
    Ok(resource.rep())
}

/// The guest's resource of a file stream. The durable host runs every operation of a file stream
/// on its [`FileInputStream`] or [`FileOutputStream`], so this resource only answers polls, which
/// are ready at once.
struct FileStreamResource;

#[async_trait::async_trait]
impl wasmtime_wasi::p2::InputStream for FileStreamResource {
    fn read(&mut self, _size: usize) -> wasmtime_wasi::p2::StreamResult<Bytes> {
        Err(file_stream_resource_used())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl wasmtime_wasi::p2::OutputStream for FileStreamResource {
    fn write(&mut self, _bytes: Bytes) -> wasmtime_wasi::p2::StreamResult<()> {
        Err(file_stream_resource_used())
    }

    fn flush(&mut self) -> wasmtime_wasi::p2::StreamResult<()> {
        Err(file_stream_resource_used())
    }

    fn check_write(&mut self) -> wasmtime_wasi::p2::StreamResult<usize> {
        Err(file_stream_resource_used())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl wasmtime_wasi::p2::Pollable for FileStreamResource {
    async fn ready(&mut self) {}
}

fn file_stream_resource_used() -> wasmtime_wasi::p2::StreamError {
    wasmtime_wasi::p2::StreamError::trap(
        "a file stream operation must run through the durable host",
    )
}

/// Converts the failure of a file stream operation: a filesystem error code fails the operation,
/// and a trap, such as an interruption, stays a trap.
fn p2_stream_error(error: FsError) -> wasmtime_wasi::p2::StreamError {
    match error.downcast() {
        Ok(code) => wasmtime_wasi::p2::StreamError::LastOperationFailed(code.into()),
        Err(trap) => wasmtime_wasi::p2::StreamError::Trap(trap),
    }
}

fn p2_output_stream_error_code(error: &wasmtime::Error) -> Option<ErrorCode> {
    error.downcast_ref::<ErrorCode>().copied()
}

fn p2_timestamp(seconds: u64, nanoseconds: u32) -> Result<SystemTime, ErrorCode> {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::new(seconds, nanoseconds))
        .ok_or(ErrorCode::Overflow)
}

fn p2_validate_time(requested: NewTimestamp) -> Result<(), FsError> {
    match requested {
        NewTimestamp::Timestamp(timestamp) => {
            p2_timestamp(timestamp.seconds, timestamp.nanoseconds)
                .map(|_| ())
                .map_err(Into::into)
        }
        NewTimestamp::NoChange | NewTimestamp::Now => Ok(()),
    }
}

/// Converts P2 timestamp requests into agent-filesystem changes for `set-times` calls.
/// Values outside `SystemTime` return `Overflow` before either timestamp is changed.
pub(in crate::wasi_filesystem) fn p2_time_changes(
    accessed: NewTimestamp,
    modified: NewTimestamp,
) -> Result<TimeChanges, FsError> {
    p2_validate_time(accessed)?;
    p2_validate_time(modified)?;
    Ok(TimeChanges {
        accessed: p2_time_change(accessed)?,
        modified: p2_time_change(modified)?,
    })
}

fn p2_time_change(requested: NewTimestamp) -> Result<TimeChange, FsError> {
    match requested {
        NewTimestamp::NoChange => Ok(TimeChange::Keep),
        NewTimestamp::Now => Ok(TimeChange::Now),
        NewTimestamp::Timestamp(timestamp) => {
            p2_timestamp(timestamp.seconds, timestamp.nanoseconds)
                .map(TimeChange::Set)
                .map_err(Into::into)
        }
    }
}

#[cfg(test)]
pub(in crate::wasi_filesystem) fn p2_visible_descriptor_flags(
    mut flags: DescriptorFlags,
    read_only: bool,
) -> DescriptorFlags {
    if read_only {
        flags &= !DescriptorFlags::WRITE;
    }
    flags
}

impl<Ctx: WorkerCtx> HostDescriptor for DurableWorkerCtx<Ctx> {
    async fn read_via_stream(
        &mut self,
        self_: Resource<Descriptor>,
        offset: Filesize,
    ) -> Result<Resource<InputStream>, FsError> {
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Read, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "read_via_stream");
        if descriptor.with_node(|node| !matches!(node, OpenNode::File(_))) {
            return Err(ErrorCode::BadDescriptor.into());
        }
        if !p2_agent_flags(&descriptor)?.contains(DescriptorFlags::READ) {
            return Err(ErrorCode::NotPermitted.into());
        }
        let resource: wasmtime_wasi::p2::DynInputStream = Box::new(FileStreamResource);
        let resource = self.table().push(resource)?;
        self.register_filesystem_input_stream(
            resource.rep(),
            FileInputStream {
                descriptor,
                offset,
                state: FileStreamState::Open,
                effects: FileStreamEffects {
                    permit,
                    next_point: 0,
                },
            },
        );
        Ok(resource)
    }

    async fn write_via_stream(
        &mut self,
        fd: Resource<Descriptor>,
        offset: Filesize,
    ) -> Result<Resource<OutputStream>, FsError> {
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "write_via_stream");
        let flags = p2_agent_flags(&descriptor)?;
        if !flags.contains(DescriptorFlags::WRITE) {
            return Err(ErrorCode::NotPermitted.into());
        }
        let resource: wasmtime_wasi::p2::DynOutputStream = Box::new(FileStreamResource);
        let resource = self.table().push(resource)?;
        self.register_filesystem_output_stream(
            resource.rep(),
            FileOutputStream {
                descriptor,
                placement: WritePlacement::At(offset),
                state: FileStreamState::Open,
                effects: FileStreamEffects {
                    permit,
                    next_point: 0,
                },
            },
        );
        Ok(resource)
    }

    async fn append_via_stream(
        &mut self,
        fd: Resource<Descriptor>,
    ) -> Result<Resource<OutputStream>, FsError> {
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "append_via_stream");
        let flags = p2_agent_flags(&descriptor)?;
        if !flags.contains(DescriptorFlags::WRITE) {
            return Err(ErrorCode::NotPermitted.into());
        }
        let resource: wasmtime_wasi::p2::DynOutputStream = Box::new(FileStreamResource);
        let resource = self.table().push(resource)?;
        self.register_filesystem_output_stream(
            resource.rep(),
            FileOutputStream {
                descriptor,
                placement: WritePlacement::Append,
                state: FileStreamState::Open,
                effects: FileStreamEffects {
                    permit,
                    next_point: 0,
                },
            },
        );
        Ok(resource)
    }

    async fn advise(
        &mut self,
        self_: Resource<Descriptor>,
        _offset: Filesize,
        _length: Filesize,
        _advice: Advice,
    ) -> Result<(), FsError> {
        self.observe_function_call("filesystem::types::descriptor", "advise");
        let descriptor = p2_agent_descriptor(self, &self_)?;
        if descriptor.with_node(|node| matches!(node, OpenNode::Directory(_))) {
            return Err(ErrorCode::BadDescriptor.into());
        }
        Ok(())
    }

    async fn sync_data(&mut self, self_: Resource<Descriptor>) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let _permit = authorize_paths(self, &[(FilesystemVerb::Write, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "sync_data");
        let operation = descriptor.with_node(|node| route_flush(&generation_handle, node, true))?;
        observe_p2_filesystem(self.create_interrupt_signal(), operation).await
    }

    async fn get_flags(&mut self, fd: Resource<Descriptor>) -> Result<DescriptorFlags, FsError> {
        self.observe_function_call("filesystem::types::descriptor", "get_flags");

        let descriptor = p2_agent_descriptor(self, &fd)?;
        p2_agent_flags(&descriptor)
    }

    async fn get_type(&mut self, self_: Resource<Descriptor>) -> Result<DescriptorType, FsError> {
        self.observe_function_call("filesystem::types::descriptor", "get_type");
        let descriptor = p2_agent_descriptor(self, &self_)?;
        Ok(p2_agent_descriptor_type(
            descriptor.with_node(OpenNode::kind),
        ))
    }

    async fn set_size(&mut self, fd: Resource<Descriptor>, size: Filesize) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "set_size");
        if descriptor.with_node(|node| matches!(node, OpenNode::Directory(_))) {
            return Err(ErrorCode::BadDescriptor.into());
        }
        let operation =
            descriptor.with_node(|node| route_set_size(&generation_handle, node, size))?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), operation),
            )
            .await
    }

    async fn set_times(
        &mut self,
        fd: Resource<Descriptor>,
        data_access_timestamp: NewTimestamp,
        data_modification_timestamp: NewTimestamp,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "set_times");
        let operation = descriptor.with_node(|node| {
            route_set_times(
                &generation_handle,
                AgentTarget::Open(node),
                data_access_timestamp,
                data_modification_timestamp,
            )
        })?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), operation),
            )
            .await
    }

    async fn read(
        &mut self,
        self_: Resource<Descriptor>,
        length: Filesize,
        offset: Filesize,
    ) -> Result<(Vec<u8>, bool), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Read, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "read");
        let length = usize::try_from(length).unwrap_or(usize::MAX).min(64 * 1024);
        let call = descriptor.with_node(|node| match node {
            OpenNode::File(file) => agent_filesystem::read_file(
                &generation_handle,
                file,
                agent_filesystem::ReadRange { offset, length },
            )
            .map_err(|error| p2_agent_error(AgentFilesystemError::Access(error))),
            OpenNode::Directory(_) => Err(ErrorCode::BadDescriptor.into()),
        })?;
        let bytes = permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    call.await.map_err(p2_agent_error)
                }),
            )
            .await?;
        let eof = bytes.is_empty();
        Ok((bytes.to_vec(), eof))
    }

    async fn write(
        &mut self,
        fd: Resource<Descriptor>,
        buffer: Vec<u8>,
        offset: Filesize,
    ) -> Result<Filesize, FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "write");
        let operation = descriptor.with_node(|node| match node {
            OpenNode::File(file) => {
                route_write(&generation_handle, file, offset, Bytes::from(buffer))
            }
            OpenNode::Directory(_) => Err(ErrorCode::BadDescriptor.into()),
        })?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), operation),
            )
            .await
    }

    async fn read_directory(
        &mut self,
        self_: Resource<Descriptor>,
    ) -> Result<Resource<DirectoryEntryStream>, FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let permit = authorize_paths(self, &[(FilesystemVerb::List, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "read_directory");
        let call = descriptor.with_node(|node| match node {
            OpenNode::Directory(directory) => {
                agent_filesystem::list_directory(&generation_handle, directory)
                    .map_err(|error| p2_agent_error(AgentFilesystemError::Access(error)))
            }
            OpenNode::File(_) => Err(ErrorCode::NotDirectory.into()),
        })?;
        let mut entries = permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    call.await.map_err(p2_agent_error)
                }),
            )
            .await?
            .into_iter()
            .map(|entry| {
                Ok(DirectoryEntry {
                    type_: p2_agent_descriptor_type(entry.kind),
                    name: entry
                        .name
                        .into_string()
                        .map_err(|_| FsError::from(ErrorCode::IllegalByteSequence))?,
                })
            })
            .collect::<Result<Vec<_>, FsError>>()?;
        entries.sort_by_key(|entry| entry.name.clone());

        let size = DirectoryEntryStreamSize::of(&entries);
        let stream = self
            .table()
            .push(ReaddirIterator::new(entries.into_iter().map(Ok)))?;
        self.directory_entry_streams().insert(stream.rep(), size);
        Ok(stream)
    }

    async fn sync(&mut self, self_: Resource<Descriptor>) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let path = p2_descriptor_guest_path(&descriptor, "")?;
        let _permit = authorize_paths(self, &[(FilesystemVerb::Write, path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "sync");
        let operation =
            descriptor.with_node(|node| route_flush(&generation_handle, node, false))?;
        observe_p2_filesystem(self.create_interrupt_signal(), operation).await
    }

    async fn create_directory_at(
        &mut self,
        self_: Resource<Descriptor>,
        path: String,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, &path)?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, guest_path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "create_directory_at");
        let target = p2_agent_path_target(&descriptor, path)?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    route_create_directory(&generation_handle, target).await
                }),
            )
            .await
    }

    async fn stat(&mut self, self_: Resource<Descriptor>) -> Result<DescriptorStat, FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, "")?;
        let root_relative_path = p2_root_relative_path(&guest_path);
        let path = descriptor.path().to_path_buf();
        let immutable_initial_file = p2_is_immutable_initial_file(descriptor.with_node(|node| {
            agent_filesystem::is_immutable_initial_file(
                &generation_handle,
                &root_relative_path,
                AgentTarget::Open(node),
            )
        }))
        .await?;
        let permissions = [(FilesystemVerb::Stat, guest_path)];

        if immutable_initial_file {
            let _authorization_permit = authorize_paths(self, &permissions).await?;
            let call = descriptor.with_node(|node| {
                agent_filesystem::attributes(&generation_handle, AgentTarget::Open(node))
                    .map_err(|error| p2_agent_error(AgentFilesystemError::Access(error)))
            });
            let stat = p2_stable_initial_file_stat(self.create_interrupt_signal(), call).await?;
            self.observe_function_call("filesystem::types::descriptor", "stat");
            return Ok(stat);
        }

        // `ReadLocal`: the local stat always runs (its timestamps are then overridden by the durable
        // value), so only the file-times and a permission denial are made durable.
        let begun = DurableCallSession::<FilesystemTypesDescriptorStat, NotCancellable>::begin(
            self,
            DurableFunctionType::ReadLocal,
        )
        .await
        .map_err(FsError::trap)?;
        let request = HostRequestFileSystemPath {
            path: path.to_string_lossy().to_string(),
        };

        let call = || {
            descriptor.with_node(|node| {
                agent_filesystem::attributes(&generation_handle, AgentTarget::Open(node))
                    .map_err(|error| p2_agent_error(AgentFilesystemError::Access(error)))
            })
        };

        let (result, replayed) = 'resp: {
            let (handle, replayed) = match begun.resolve(self).await.map_err(FsError::trap)? {
                ResolvedCall::Live(begun) => {
                    if let Err(denial) = live_permission_decision(self, &permissions)
                        .await
                        .map_err(FsError::trap)?
                    {
                        let denied = begun
                            .start_live_denied(self, request, denial)
                            .await
                            .map_err(|error| FsError::trap(wasmtime::Error::from_anyhow(error)))?;
                        break 'resp (denied, false);
                    }
                    let handle = begun
                        .start_live(self, request)
                        .await
                        .map_err(FsError::trap)?;
                    (handle, false)
                }
                ResolvedCall::Replay(handle) => (handle, true),
            };
            let result = handle
                .run(self, async |ctx| -> wasmtime::Result<_> {
                    let stat = p2_local_stat(ctx.create_interrupt_signal(), call()).await?;
                    Ok(HostResponseFileSystemStat {
                        result: stat.map_err(crate::wasi_oplog::filesystem::record_fs_error),
                    })
                })
                .await
                .map_err(FsError::trap)?;
            (result, replayed)
        };

        p2_recorded_stat_result(
            result.result,
            replayed.then_some(|accessed, modified| {
                descriptor.with_node(|node| {
                    route_replay_times(
                        &generation_handle,
                        AgentTarget::Open(node),
                        accessed,
                        modified,
                    )
                })
            }),
        )
        .await
    }

    async fn stat_at(
        &mut self,
        self_: Resource<Descriptor>,
        path_flags: PathFlags,
        path: String,
    ) -> Result<DescriptorStat, FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, &path)?;
        let root_relative_path = p2_root_relative_path(&guest_path);
        let permissions = [(FilesystemVerb::Stat, guest_path)];
        let full_path = descriptor.path().join(path.clone());
        let target = p2_agent_path_target(&descriptor, path.clone())?;
        let follow = if path_flags.contains(PathFlags::SYMLINK_FOLLOW) {
            agent_filesystem::Follow::Yes
        } else {
            agent_filesystem::Follow::No
        };
        let immutable_initial_file =
            p2_is_immutable_initial_file(agent_filesystem::is_immutable_initial_file(
                &generation_handle,
                &root_relative_path,
                AgentTarget::Path(&target, follow),
            ))
            .await?;

        if immutable_initial_file {
            let _authorization_permit = authorize_paths(self, &permissions).await?;
            let call = agent_filesystem::attributes(
                &generation_handle,
                AgentTarget::Path(&target, follow),
            )
            .map_err(|error| p2_agent_error(AgentFilesystemError::Access(error)));
            let stat = p2_stable_initial_file_stat(self.create_interrupt_signal(), call).await?;
            self.observe_function_call("filesystem::types::descriptor", "stat_at");
            return Ok(stat);
        }

        // `ReadLocal`: the local stat always runs (its timestamps are then overridden by the durable
        // value), so only the file-times and a permission denial are made durable.
        let begun = DurableCallSession::<FilesystemTypesDescriptorStatAt, NotCancellable>::begin(
            self,
            DurableFunctionType::ReadLocal,
        )
        .await
        .map_err(FsError::trap)?;
        let request = HostRequestFileSystemPath {
            path: full_path.to_string_lossy().to_string(),
        };

        let call = || {
            agent_filesystem::attributes(&generation_handle, AgentTarget::Path(&target, follow))
                .map_err(|error| p2_agent_error(AgentFilesystemError::Access(error)))
        };

        let (result, replayed) = 'resp: {
            let (handle, replayed) = match begun.resolve(self).await.map_err(FsError::trap)? {
                ResolvedCall::Live(begun) => {
                    if let Err(denial) = live_permission_decision(self, &permissions)
                        .await
                        .map_err(FsError::trap)?
                    {
                        let denied = begun
                            .start_live_denied(self, request, denial)
                            .await
                            .map_err(|error| FsError::trap(wasmtime::Error::from_anyhow(error)))?;
                        break 'resp (denied, false);
                    }
                    let handle = begun
                        .start_live(self, request)
                        .await
                        .map_err(FsError::trap)?;
                    (handle, false)
                }
                ResolvedCall::Replay(handle) => (handle, true),
            };
            let result = handle
                .run(self, async |ctx| -> wasmtime::Result<_> {
                    let stat = p2_local_stat(ctx.create_interrupt_signal(), call()).await?;
                    Ok(HostResponseFileSystemStat {
                        result: stat.map_err(crate::wasi_oplog::filesystem::record_fs_error),
                    })
                })
                .await
                .map_err(FsError::trap)?;
            (result, replayed)
        };

        p2_recorded_stat_result(
            result.result,
            replayed.then_some(|accessed, modified| {
                route_replay_times(
                    &generation_handle,
                    AgentTarget::Path(&target, follow),
                    accessed,
                    modified,
                )
            }),
        )
        .await
    }

    async fn set_times_at(
        &mut self,
        fd: Resource<Descriptor>,
        path_flags: PathFlags,
        path: String,
        data_access_timestamp: NewTimestamp,
        data_modification_timestamp: NewTimestamp,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, &path)?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, guest_path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "set_times_at");
        let target = p2_agent_path_target(&descriptor, path)?;
        let follow = if path_flags.contains(PathFlags::SYMLINK_FOLLOW) {
            agent_filesystem::Follow::Yes
        } else {
            agent_filesystem::Follow::No
        };
        let operation = route_set_times(
            &generation_handle,
            AgentTarget::Path(&target, follow),
            data_access_timestamp,
            data_modification_timestamp,
        )?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), operation),
            )
            .await
    }

    async fn link_at(
        &mut self,
        self_: Resource<Descriptor>,
        old_path_flags: PathFlags,
        old_path: String,
        new_descriptor: Resource<Descriptor>,
        new_path: String,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let source_descriptor = p2_agent_descriptor(self, &self_)?;
        let destination_descriptor = p2_agent_descriptor(self, &new_descriptor)?;
        let source_path = p2_descriptor_guest_path(&source_descriptor, &old_path)?;
        let destination_path = p2_descriptor_guest_path(&destination_descriptor, &new_path)?;
        let permit = authorize_paths(
            self,
            &[
                (FilesystemVerb::Read, source_path),
                (FilesystemVerb::Write, destination_path),
            ],
        )
        .await?;
        self.observe_function_call("filesystem::types::descriptor", "link_at");
        let source = p2_agent_path_target(&source_descriptor, old_path)?;
        let destination = p2_agent_path_target(&destination_descriptor, new_path)?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    route_hard_link(&generation_handle, source, old_path_flags, destination).await
                }),
            )
            .await
    }

    async fn open_at(
        &mut self,
        self_: Resource<Descriptor>,
        path_flags: PathFlags,
        path: String,
        open_flags: OpenFlags,
        flags: DescriptorFlags,
    ) -> Result<Resource<Descriptor>, FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, &path)?;
        let mut permissions = Vec::new();
        if flags.contains(DescriptorFlags::READ) {
            permissions.push((FilesystemVerb::Read, guest_path.clone()));
        }
        if flags.contains(DescriptorFlags::WRITE)
            || open_flags.intersects(OpenFlags::CREATE | OpenFlags::TRUNCATE)
        {
            permissions.push((FilesystemVerb::Write, guest_path.clone()));
        }
        if open_flags.contains(OpenFlags::DIRECTORY) {
            permissions.push((FilesystemVerb::List, guest_path));
        }
        let permit = authorize_paths(self, &permissions).await?;
        self.observe_function_call("filesystem::types::descriptor", "open_at");
        let descriptor_path = descriptor.path().join(&path);
        let target = p2_agent_path_target(&descriptor, path)?;
        let interrupt = self.create_interrupt_signal();
        let opened = permit
            .run(0, async move {
                route_open(
                    &generation_handle,
                    target,
                    path_flags,
                    open_flags,
                    flags,
                    interrupt,
                )
                .await
            })
            .await?;
        Ok(push_agent_descriptor(
            self,
            AgentDescriptor::new(opened.node, descriptor_path),
        )?)
    }

    async fn readlink_at(
        &mut self,
        self_: Resource<Descriptor>,
        path: String,
    ) -> Result<String, FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, &path)?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Stat, guest_path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "readlink_at");
        let target = p2_agent_path_target(&descriptor, path)?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    route_symlink_target(&generation_handle, target).await
                }),
            )
            .await
    }

    async fn remove_directory_at(
        &mut self,
        self_: Resource<Descriptor>,
        path: String,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &self_)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, &path)?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Delete, guest_path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "remove_directory_at");
        let target = p2_agent_path_target(&descriptor, path)?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    route_remove_directory(&generation_handle, target).await
                }),
            )
            .await
    }

    async fn rename_at(
        &mut self,
        old_fd: Resource<Descriptor>,
        old_path: String,
        new_fd: Resource<Descriptor>,
        new_path: String,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let source_descriptor = p2_agent_descriptor(self, &old_fd)?;
        let destination_descriptor = p2_agent_descriptor(self, &new_fd)?;
        let source_path = p2_descriptor_guest_path(&source_descriptor, &old_path)?;
        let destination_path = p2_descriptor_guest_path(&destination_descriptor, &new_path)?;
        let permit = authorize_paths(
            self,
            &[
                (FilesystemVerb::Delete, source_path),
                (FilesystemVerb::Write, destination_path),
            ],
        )
        .await?;
        self.observe_function_call("filesystem::types::descriptor", "rename_at");
        let source = p2_agent_path_target(&source_descriptor, old_path)?;
        let destination = p2_agent_path_target(&destination_descriptor, new_path)?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    route_rename(&generation_handle, source, destination).await
                }),
            )
            .await
    }

    async fn symlink_at(
        &mut self,
        fd: Resource<Descriptor>,
        old_path: String,
        new_path: String,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let destination_path = p2_descriptor_guest_path(&descriptor, &new_path)?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Write, destination_path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "symlink_at");
        let destination = p2_agent_path_target(&descriptor, new_path)?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    route_create_symlink(&generation_handle, destination, old_path).await
                }),
            )
            .await
    }

    async fn unlink_file_at(
        &mut self,
        fd: Resource<Descriptor>,
        path: String,
    ) -> Result<(), FsError> {
        let generation_handle = self.filesystem_generation_handle();
        let descriptor = p2_agent_descriptor(self, &fd)?;
        let guest_path = p2_descriptor_guest_path(&descriptor, &path)?;
        let permit = authorize_paths(self, &[(FilesystemVerb::Delete, guest_path)]).await?;
        self.observe_function_call("filesystem::types::descriptor", "unlink_file_at");
        let target = p2_agent_path_target(&descriptor, path)?;
        permit
            .run(
                0,
                observe_p2_filesystem(self.create_interrupt_signal(), async move {
                    route_unlink(&generation_handle, target, ObjectKind::File).await
                }),
            )
            .await
    }

    async fn is_same_object(
        &mut self,
        self_: Resource<Descriptor>,
        other: Resource<Descriptor>,
    ) -> wasmtime::Result<bool> {
        self.observe_function_call("filesystem::types::descriptor", "is_same_object");
        let generation_handle = self.filesystem_generation_handle();
        let left = p2_agent_descriptor(self, &self_)?;
        let right = p2_agent_descriptor(self, &other)?;
        let call = AgentDescriptor::with_nodes(&left, &right, |left, right| {
            agent_filesystem::is_same_object(&generation_handle, left, right)
        });
        observe_filesystem_operation(
            self.create_interrupt_signal(),
            run_agent_filesystem_call(call),
        )
        .await
        .map_err(wasmtime::Error::from)?
        .map_err(agent_filesystem_trap)
    }

    async fn metadata_hash(
        &mut self,
        self_: Resource<Descriptor>,
    ) -> Result<MetadataHashValue, FsError> {
        self.observe_function_call("filesystem::types::descriptor", "metadata_hash");

        // Using the WASI stat function as it guarantees the file times are preserved
        let metadata = self.stat(self_).await?;

        Ok(calculate_metadata_hash(&metadata))
    }

    async fn metadata_hash_at(
        &mut self,
        self_: Resource<Descriptor>,
        path_flags: PathFlags,
        path: String,
    ) -> Result<MetadataHashValue, FsError> {
        self.observe_function_call("filesystem::types::descriptor", "metadata_hash_at");
        // Using the WASI stat_at function as it guarantees the file times are preserved
        let metadata = self.stat_at(self_, path_flags, path).await?;

        Ok(calculate_metadata_hash(&metadata))
    }

    fn drop(&mut self, rep: Resource<Descriptor>) -> wasmtime::Result<()> {
        self.observe_function_call("filesystem::types::descriptor", "drop");
        delete_agent_descriptor(self, rep)?;
        Ok(())
    }
}

impl<Ctx: WorkerCtx> HostDirectoryEntryStream for DurableWorkerCtx<Ctx> {
    async fn read_directory_entry(
        &mut self,
        self_: Resource<DirectoryEntryStream>,
    ) -> Result<Option<DirectoryEntry>, FsError> {
        self.observe_function_call(
            "filesystem::types::directory_entry_stream",
            "read_directory_entry",
        );
        let rep = self_.rep();
        let mut view = self.as_wasi_view();
        let entry =
            HostDirectoryEntryStream::read_directory_entry(&mut view.filesystem(), self_).await?;
        if let (Some(entry), Some(size)) = (&entry, self.directory_entry_streams().get_mut(&rep)) {
            size.take(entry);
        }
        Ok(entry)
    }

    fn drop(&mut self, rep: Resource<DirectoryEntryStream>) -> wasmtime::Result<()> {
        self.observe_function_call("filesystem::types::directory_entry_stream", "drop");
        self.directory_entry_streams().remove(&rep.rep());
        HostDirectoryEntryStream::drop(&mut self.as_wasi_view().filesystem(), rep)
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    fn filesystem_error_code(
        &mut self,
        err: Resource<Error>,
    ) -> wasmtime::Result<Option<ErrorCode>> {
        if let Some(error) = p2_output_stream_error_code(self.table().get(&err)?) {
            return Ok(Some(error));
        }
        Host::filesystem_error_code(&mut self.as_wasi_view().filesystem(), err)
    }

    fn convert_error_code(&mut self, err: FsError) -> wasmtime::Result<ErrorCode> {
        Host::convert_error_code(&mut self.as_wasi_view().filesystem(), err)
    }
}

fn calculate_metadata_hash(meta: &DescriptorStat) -> MetadataHashValue {
    let (lower, upper) = calculate_metadata_hash_parts(
        meta.data_modification_timestamp
            .map(|t| (t.seconds, t.nanoseconds)),
        meta.size,
    );
    MetadataHashValue { lower, upper }
}

#[cfg(test)]
mod tests {
    use super::*;

    use test_r::test;

    fn error_code<T: std::fmt::Debug>(result: Result<T, FsError>) -> ErrorCode {
        result.unwrap_err().downcast().unwrap()
    }

    #[test]
    async fn immutable_initial_file_stat_interrupts_pending_observation() {
        use golem_common::model::InterruptKind;

        let kind = InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            p2_stable_initial_file_stat(
                Box::pin(std::future::ready(kind)),
                Ok(std::future::pending()),
            ),
        )
        .await
        .expect("immutable stat must stop observing a pending filesystem call");
        let error = result.unwrap_err().downcast().unwrap_err();
        assert_eq!(error.downcast_ref::<InterruptKind>(), Some(&kind));
    }

    #[test]
    async fn immutable_initial_file_stat_prefers_completion_and_clears_timestamps() {
        use golem_common::model::InterruptKind;

        let kind = InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
        let stat = p2_stable_initial_file_stat(
            Box::pin(std::future::ready(kind)),
            Ok(std::future::ready(Ok(AgentAttributes {
                kind: ObjectKind::File,
                link_count: 1,
                size: 42,
                read_only: true,
                accessed: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(123)),
                modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(456)),
            }))),
        )
        .await
        .unwrap();
        assert_eq!(stat.size, 42);
        assert_eq!(stat.link_count, 1);
        assert!(matches!(stat.type_, DescriptorType::RegularFile));
        assert!(stat.data_access_timestamp.is_none());
        assert!(stat.data_modification_timestamp.is_none());
    }

    #[test]
    fn read_only_descriptor_flags_remove_only_write() {
        let flags =
            DescriptorFlags::READ | DescriptorFlags::WRITE | DescriptorFlags::FILE_INTEGRITY_SYNC;

        assert_eq!(p2_visible_descriptor_flags(flags, false), flags);
        assert_eq!(
            p2_visible_descriptor_flags(flags, true),
            DescriptorFlags::READ | DescriptorFlags::FILE_INTEGRITY_SYNC
        );
    }

    #[test]
    fn p2_timestamp_validation_accepts_representable_values_and_rejects_overflow() {
        assert_eq!(
            p2_timestamp(12, 345).unwrap(),
            SystemTime::UNIX_EPOCH + Duration::new(12, 345)
        );
        assert!(p2_validate_time(NewTimestamp::NoChange).is_ok());
        assert!(p2_validate_time(NewTimestamp::Now).is_ok());
        assert_eq!(
            error_code(p2_validate_time(NewTimestamp::Timestamp(Datetime {
                seconds: u64::MAX,
                nanoseconds: 0,
            }))),
            ErrorCode::Overflow
        );
    }

    #[test]
    fn p2_stream_failure_preserves_guest_error_code_and_traps() {
        let error = p2_stream_error(ErrorCode::Quota.into());
        let wasmtime_wasi::p2::StreamError::LastOperationFailed(error) = error else {
            panic!("quota completion did not become a failed stream operation");
        };
        assert_eq!(p2_output_stream_error_code(&error), Some(ErrorCode::Quota));

        let trap = p2_stream_error(FsError::trap(wasmtime::Error::msg("interrupted")));
        assert!(matches!(trap, wasmtime_wasi::p2::StreamError::Trap(_)));
    }

    #[test]
    fn p2_link_maps_cross_project_and_native_cross_device_without_trapping() {
        assert_eq!(
            error_code::<()>(Err(p2_link_access_error(
                agent_filesystem::AccessError::WrongGeneration
            ))),
            ErrorCode::CrossDevice
        );
        assert_eq!(
            error_code::<()>(Err(p2_link_access_error(
                agent_filesystem::AccessError::NotPermitted
            ))),
            ErrorCode::NotPermitted
        );
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use test_r::test;

        #[test]
        fn p2_link_maps_native_cross_device_without_trapping() {
            let sandbox = FilesystemStorageError::io(
                "hard link",
                None,
                std::io::Error::from_raw_os_error(libc::EXDEV),
            );
            assert_eq!(
                error_code::<()>(Err(p2_agent_error(AgentFilesystemError::Sandbox(sandbox)))),
                ErrorCode::CrossDevice
            );
        }
    }
}
