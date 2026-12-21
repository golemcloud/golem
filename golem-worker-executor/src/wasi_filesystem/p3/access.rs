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
use crate::durable_host::concurrent::{CompletionDelivery, DurableAccess};
use crate::worker::suspension::GuestBlockWaiter;
use golem_common::SafeDisplay;

pub(super) fn filesystem_interrupt<Ctx: WorkerCtx, U: Send + 'static>(
    accessor: &impl DurableAccess<U, DurableP3<Ctx>>,
) -> FilesystemInterruptSignal {
    accessor.with(|mut access| {
        durable_worker_ctx::<Ctx, U>(access.data_mut()).create_interrupt_signal()
    })
}

/// The Store's filesystem generation handle now. A stream takes it at each of its operations:
/// replay can hand a stream over to live work, which replaces the handle.
pub fn filesystem_generation<Ctx: WorkerCtx, U: Send + 'static>(
    accessor: &impl DurableAccess<U, DurableP3<Ctx>>,
) -> FilesystemGenerationHandle {
    accessor.with(|mut access| {
        durable_worker_ctx::<Ctx, U>(access.data_mut()).filesystem_generation_handle()
    })
}

pub(super) async fn observe_p3_filesystem<T>(
    interrupt: FilesystemInterruptSignal,
    operation: impl Future<Output = FilesystemResult<T>>,
) -> FilesystemResult<T> {
    observe_filesystem_operation(interrupt, operation)
        .await
        .map_err(FilesystemError::trap)?
}

/// Checks the filesystem permissions of a protected guest import in a durable call, so that
/// replay returns the recorded decision instead of checking again. It reserves the invocation id
/// of the import, so it must run before the import's first `await`.
pub(super) async fn authorize_paths<Ctx: WorkerCtx, U: Send + 'static>(
    accessor: &Accessor<U, DurableP3<Ctx>>,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
) -> FilesystemResult<Option<LiveAuthorizationPermit>> {
    reserve_invocation_id_before_await(accessor, durable_worker_ctx::<Ctx, U>)
        .map_err(|error| FilesystemError::trap(wasmtime::Error::from(error)))?;
    let (response, permit) = run_permission_checked_access::<Ctx, U, FilesystemPermissionCheck>(
        accessor,
        permission_check_request(requests),
        requests,
        async || -> wasmtime::Result<_> { Ok(HostResponsePermissionCheck { result: Ok(()) }) },
    )
    .await
    .map_err(FilesystemError::trap)?;
    match response.result {
        Ok(()) => Ok(permit),
        Err(_) => Err(types::ErrorCode::NotPermitted.into()),
    }
}

/// Runs the effect of a protected guest import after the filesystem permissions of `requests`
/// allowed it, at the ordering point of its permission check ([`FilesystemOrder::run`]).
///
/// `prepare` builds the effect once the import is allowed. The effect runs after the check's
/// `End` and before the guest receives the check's completion, so the check's
/// `CompletionDelivered` stays the import's last entry and follows the effect's ordering point.
/// It checks the permissions in a durable call, so it must run before the import's first
/// `await`.
pub(super) async fn run_ordered_effect<Ctx, U, T, F>(
    accessor: &Accessor<U, DurableP3<Ctx>>,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
    prepare: impl FnOnce() -> FilesystemResult<F>,
) -> FilesystemResult<T>
where
    Ctx: WorkerCtx,
    U: Send + 'static,
    T: Send + 'static,
    F: Future<Output = FilesystemResult<T>> + Send + 'static,
{
    open_ordered_stream(accessor, requests, prepare)
        .await
        .map(|(result, _)| result)
}

/// [`run_ordered_effect`] for an import that opens a file stream: its effect is the first
/// ordering point of the permission check, and the returned order gives the stream's later
/// effects and deliveries the next ones.
pub(super) async fn open_ordered_stream<Ctx, U, T, F>(
    accessor: &Accessor<U, DurableP3<Ctx>>,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
    prepare: impl FnOnce() -> FilesystemResult<F>,
) -> FilesystemResult<(T, StreamOrder)>
where
    Ctx: WorkerCtx,
    U: Send + 'static,
    T: Send + 'static,
    F: Future<Output = FilesystemResult<T>> + Send + 'static,
{
    reserve_invocation_id_before_await(accessor, durable_worker_ctx::<Ctx, U>)
        .map_err(|error| FilesystemError::trap(wasmtime::Error::from(error)))?;
    let request = permission_check_request(requests);
    let (call, decision) =
        DurableCallSession::<FilesystemPermissionCheck, Cancellable>::start_authorized_access(
            accessor,
            durable_worker_ctx::<Ctx, U>,
            DurableFunctionType::ReadLocal,
            AccessClaimOptions::default(),
            request.clone(),
            p3_permission_targets(accessor, requests),
        )
        .await
        .map_err(FilesystemError::trap)?;
    let denied = decision
        .and_then(Result::err)
        .map(|denial| FilesystemPermissionCheck::denied(&request, &denial));
    let release =
        EffectRelease::AtGuestBlock(GuestBlockWaiter::of_activity(accessor.runtime_activity()));
    let (outcome, delivery) =
        finish_ordered_stream(accessor, call, denied, release, prepare).await?;
    delivery
        .deliver_at_accessor_terminal(accessor)
        .await
        .map_err(|error| FilesystemError::trap(wasmtime::Error::from(error)))?;
    outcome
}

/// Completes permission admission and rebuilds the effect before releasing its result. Guest
/// imports and native operations differ only in how they deliver the returned completion token.
pub async fn finish_ordered_stream<Ctx, U, T, F, P>(
    accessor: &impl DurableAccess<U, DurableP3<Ctx>>,
    call: DurableCallSession<FilesystemPermissionCheck, P>,
    denied: Option<HostResponsePermissionCheck>,
    release: EffectRelease,
    prepare: impl FnOnce() -> FilesystemResult<F>,
) -> FilesystemResult<(FilesystemResult<(T, StreamOrder)>, CompletionDelivery)>
where
    Ctx: WorkerCtx,
    U: Send + 'static,
    T: Send + 'static,
    F: Future<Output = FilesystemResult<T>> + Send + 'static,
    P: DropPolicy,
{
    let anchor = call.start_index();
    let allowed = HostResponsePermissionCheck { result: Ok(()) };
    let terminal_error = |error: TerminalCallError| {
        FilesystemError::trap(wasmtime::Error::from_anyhow(error.into_marked_anyhow()))
    };
    let persisted = call.is_persisted();
    let (history, (response, delivery)) = if call.is_live() {
        let response = denied.unwrap_or(allowed);
        let completed = call
            .complete_access_deferred(accessor, durable_worker_ctx::<Ctx, U>, response)
            .await
            .map_err(terminal_error)?;
        let history = if persisted {
            EffectHistory::Live
        } else {
            EffectHistory::Unpersisted
        };
        (history, completed)
    } else {
        let replayed = match call
            .replay_access_deferred(accessor, durable_worker_ctx::<Ctx, U>)
            .await
            .map_err(|error| FilesystemError::trap(wasmtime::Error::from(error)))?
        {
            DeferredCallReplayOutcome::Replayed(response, delivery) => (response, delivery),
            DeferredCallReplayOutcome::Incomplete(call) => call
                .complete_access_deferred(accessor, durable_worker_ctx::<Ctx, U>, allowed)
                .await
                .map_err(terminal_error)?,
        };
        (EffectHistory::Recorded, replayed)
    };
    let outcome = match response.result {
        Err(_) => Err(types::ErrorCode::NotPermitted.into()),
        Ok(()) => match prepare() {
            Ok(effect) => {
                let order = accessor.with(|mut access| {
                    durable_worker_ctx::<Ctx, U>(access.data_mut()).filesystem_order(release)
                });
                match order.run(anchor, 0, history, effect).await {
                    Ok(result) => result
                        .map(|result| (result, StreamOrder::new(accessor, anchor, history, 1))),
                    Err(error) => Err(FilesystemError::trap(wasmtime::Error::from(error))),
                }
            }
            Err(error) => Err(error),
        },
    };
    Ok((outcome, delivery))
}

/// The ordering points of a file stream after the call that opened it. Each effect of the
/// stream (a read or a write of a chunk) and each delivery of a result to the guest (a read
/// chunk, a write acknowledgement, the stream's result) is the next ordering point of the open
/// call's `Start`, so replay runs and releases them where the live run did. The stream runs in a
/// task of the Store, not in an import, so its effects and deliveries wait for blocks that no
/// import holds.
pub struct StreamOrder {
    order: FilesystemOrder,
    anchor: OplogIndex,
    history: EffectHistory,
    next_point: u64,
}

impl StreamOrder {
    pub fn new<Ctx: WorkerCtx, U: Send + 'static>(
        accessor: &impl DurableAccess<U, DurableP3<Ctx>>,
        anchor: OplogIndex,
        history: EffectHistory,
        next_point: u64,
    ) -> Self {
        let order = accessor.with(|mut access| {
            durable_worker_ctx::<Ctx, U>(access.data_mut())
                .filesystem_order(EffectRelease::AtGuestBlock(GuestBlockWaiter::Input))
        });
        Self {
            order,
            anchor,
            history,
            next_point,
        }
    }

    /// Runs `effect` at the next ordering point.
    pub async fn effect<T: Send + 'static>(
        &mut self,
        effect: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, WorkerExecutorError> {
        let point = self.take_point();
        self.order
            .clone()
            .run(self.anchor, point, self.history, effect)
            .await
    }

    /// Waits for the place of the next delivery to the guest.
    pub async fn delivery(&mut self) -> Result<FilesystemDelivery, WorkerExecutorError> {
        let point = self.take_point();
        self.order.delivery(self.anchor, point, self.history).await
    }

    fn take_point(&mut self) -> u64 {
        let point = self.next_point;
        self.next_point += 1;
        point
    }
}

/// Constructs the targets of a filesystem permission check without making a live decision.
fn p3_permission_targets<Ctx: WorkerCtx, U: 'static>(
    accessor: &Accessor<U, DurableP3<Ctx>>,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
) -> Result<Vec<PermissionTarget>, String> {
    accessor
        .with(|mut access| {
            let ctx = durable_worker_ctx::<Ctx, U>(access.data_mut());
            filesystem_permission_targets(ctx, requests)
        })
        .map_err(|error| error.to_safe_string())
}

/// Runs a `ReadLocal` durable call that the filesystem permissions of `requests` can deny, and
/// returns its response with the permit of an allowed live decision.
pub(super) async fn run_permission_checked_access<Ctx, U, Pair>(
    accessor: &Accessor<U, DurableP3<Ctx>>,
    request: Pair::Req,
    requests: &[(FilesystemVerb, CanonicalGuestPath)],
    live: impl AsyncFnOnce() -> wasmtime::Result<Pair::Resp>,
) -> wasmtime::Result<(Pair::Resp, Option<LiveAuthorizationPermit>)>
where
    Ctx: WorkerCtx,
    U: Send + 'static,
    Pair: DeniablePair,
    Pair::Req: Clone,
{
    let access = run_deniable_filesystem_access::<Ctx, U, Pair, Cancellable>(
        accessor,
        request,
        p3_permission_targets(accessor, requests),
        live,
    )
    .await?;
    Ok((access.response, access.permit))
}

/// A completed deniable filesystem call.
struct DeniableAccess<Resp> {
    response: Resp,
    /// The permit of an allowed new decision.
    permit: Option<LiveAuthorizationPermit>,
    /// The call's `Start`.
    anchor: OplogIndex,
    history: EffectHistory,
}

/// Runs a `ReadLocal` durable call checked against `targets`.
///
/// A live call decides before it writes its `Start`. A denied call records the denial in the
/// `Start` and completes with [`DeniablePair::denied`] without running `live`, so the recovery of
/// an incomplete denied `Start` gives the same response. A replayed call uses the recorded
/// decision: an incomplete `Start` without a denial was allowed, so its repair runs `live` without
/// a new decision. A new call decides after its claim resolves and before it writes its `Start`.
async fn run_deniable_filesystem_access<Ctx, U, Pair, P>(
    accessor: &impl DurableAccess<U, DurableP3<Ctx>>,
    request: Pair::Req,
    targets: Result<Vec<PermissionTarget>, String>,
    live: impl AsyncFnOnce() -> wasmtime::Result<Pair::Resp>,
) -> wasmtime::Result<DeniableAccess<Pair::Resp>>
where
    Ctx: WorkerCtx,
    U: Send + 'static,
    Pair: DeniablePair,
    Pair::Req: Clone,
    P: DropPolicy,
{
    let (call, decision) = DurableCallSession::<Pair, P>::start_authorized_access(
        accessor,
        durable_worker_ctx::<Ctx, U>,
        DurableFunctionType::ReadLocal,
        AccessClaimOptions::default(),
        request.clone(),
        targets,
    )
    .await?;
    let (mut permit, denied) = match decision {
        Some(Ok(permit)) => (Some(permit), None),
        Some(Err(denial)) => (None, Some(Pair::denied(&request, &denial))),
        None => (None, None),
    };
    let anchor = call.start_index();
    let history = match (call.is_live(), call.is_persisted()) {
        (true, true) => EffectHistory::Live,
        (true, false) => EffectHistory::Unpersisted,
        (false, _) => EffectHistory::Recorded,
    };
    let terminal_error =
        |error: TerminalCallError| wasmtime::Error::from_anyhow(error.into_marked_anyhow());
    let mut call = if call.is_live() {
        call
    } else {
        permit = None;
        match call
            .replay_access_deferred(accessor, durable_worker_ctx::<Ctx, U>)
            .await?
        {
            DeferredCallReplayOutcome::Replayed(response, delivery) => {
                accessor.deliver_completion(delivery).await?;
                return Ok(DeniableAccess {
                    response,
                    permit,
                    anchor,
                    history,
                });
            }
            DeferredCallReplayOutcome::Incomplete(call) => call,
        }
    };
    let response = match denied {
        Some(denied) => denied,
        None => live()
            .await
            .map_err(|error| wasmtime::Error::from_anyhow(call.trap(error)))?,
    };
    let (response, delivery) = call
        .complete_access_deferred(accessor, durable_worker_ctx::<Ctx, U>, response)
        .await
        .map_err(terminal_error)?;
    accessor.deliver_completion(delivery).await?;
    Ok(DeniableAccess {
        response,
        permit,
        anchor,
        history,
    })
}

fn deserialize_write_admission(
    result: Result<(), SerializableP3FileSystemError>,
) -> wasmtime::Result<Result<(), types::ErrorCode>> {
    match result {
        Ok(()) => Ok(Ok(())),
        Err(SerializableP3FileSystemError::ErrorCode(error)) => {
            Ok(Err(crate::wasi_oplog::filesystem::replay_p3_fs_code(error)))
        }
        Err(SerializableP3FileSystemError::Generic(error)) => Err(wasmtime::Error::msg(error)),
    }
}

/// Admits a stream write in a durable call. An admitted write gets the permit of a new decision
/// and the order of its stream, whose ordering points follow the admission's `Start`.
pub(super) async fn admit_stream_write<Pair, Ctx, U>(
    accessor: &Accessor<U, DurableP3<Ctx>>,
    fd: &Resource<Descriptor>,
) -> wasmtime::Result<Result<(Option<LiveAuthorizationPermit>, StreamOrder), types::ErrorCode>>
where
    Pair: DeniablePair<Req = HostRequestNoInput, Resp = HostResponseP3FileSystemWriteAdmission>,
    Ctx: WorkerCtx,
    U: Send + 'static,
{
    reserve_invocation_id_before_await(accessor, durable_worker_ctx::<Ctx, U>)
        .map_err(wasmtime::Error::from)?;
    let fd_rep = fd.rep();
    let access = run_deniable_filesystem_access::<Ctx, U, Pair, NotCancellable>(
        accessor,
        HostRequestNoInput {},
        check_stream_write::<Ctx, U>(accessor, fd_rep),
        async || -> wasmtime::Result<_> {
            Ok(HostResponseP3FileSystemWriteAdmission { result: Ok(()) })
        },
    )
    .await?;
    let order = StreamOrder::new(accessor, access.anchor, access.history, 0);
    Ok(deserialize_write_admission(access.response.result)?.map(|()| (access.permit, order)))
}

pub async fn admit_native_stream_write<Pair, Ctx>(
    context: &crate::durable_host::concurrent::SharedDurableContext<Ctx>,
    descriptor: &AgentDescriptor,
    path: CanonicalGuestPath,
) -> anyhow::Result<(Option<LiveAuthorizationPermit>, StreamOrder)>
where
    Pair: DeniablePair<Req = HostRequestNoInput, Resp = HostResponseP3FileSystemWriteAdmission>,
    Ctx: WorkerCtx,
{
    let accessor = context.p3();
    let targets = context
        .with_ctx(|ctx| filesystem_permission_targets(ctx, &[(FilesystemVerb::Write, path)]))
        .map_err(|error| error.to_safe_string());
    let access = run_deniable_filesystem_access::<Ctx, Ctx, Pair, NotCancellable>(
        &accessor,
        HostRequestNoInput {},
        targets,
        async || Ok(HostResponseP3FileSystemWriteAdmission { result: Ok(()) }),
    )
    .await?;
    deserialize_write_admission(access.response.result)?.map_err(anyhow::Error::new)?;
    if !agent_descriptor_flags(descriptor)
        .map_err(|error| match error.downcast() {
            Ok(code) => anyhow::Error::new(code),
            Err(error) => error.into(),
        })?
        .contains(types::DescriptorFlags::WRITE)
    {
        return Err(anyhow::Error::new(types::ErrorCode::NotPermitted));
    }
    Ok((
        access.permit,
        StreamOrder::new(&accessor, access.anchor, access.history, 0),
    ))
}

/// Constructs the targets of a stream write; a descriptor without a guest path denies the write.
fn check_stream_write<Ctx: WorkerCtx, U: 'static>(
    accessor: &Accessor<U, DurableP3<Ctx>>,
    fd_rep: u32,
) -> Result<Vec<PermissionTarget>, String> {
    match descriptor_guest_path_from_accessor::<Ctx, U>(accessor, &Resource::new_borrow(fd_rep), "")
    {
        Ok(path) => p3_permission_targets(accessor, &[(FilesystemVerb::Write, path)]),
        Err(_) => Err("the descriptor has no guest path".to_string()),
    }
}
