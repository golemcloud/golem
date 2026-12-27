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

use super::entity_slot::{EntitySlot, EntitySlotRegistration};
use super::file_locks::OwnerFileLocks;
use super::invocation::{interrupt_kind_in, resource_capacity_error};
use super::owner_lane::OwnerLane;
use super::owner_wallet::{OwnerWallet, WalletBaseline};
use super::state_actor::OwnerCommitController;
use super::tasks::RuntimeAppendTasks;
use super::{ObservedPrimaryStore, Worker};
use crate::durable_host::concurrent::SharedDurableContext;
use crate::durable_host::durability::GuestTaskContext;
use crate::durable_host::replay_state::{ReplayOverlap, ReplayState};
use crate::durable_host::tool::operation::OwnerToolOperations;
use crate::model::{ExecutionStatus, FailureProvenance};
use crate::services::active_agents::WorkerComponentCharge;
use crate::services::agent_filesystem::FilesystemGenerationHandle;
use crate::services::oplog::{CommitLevel, Oplog, OplogRefusal};
use crate::services::resource_limits::{
    AtomicResourceEntry, MonthlyCapacity, ResourceUsageFlusher,
};
use crate::services::{HasActiveAgents, HasComponentService, HasWasmtimeEngine, HasWorker};
use crate::workerctx::{EntityCallIdentity, WorkerCtx};
use futures::FutureExt;
#[cfg(any(test, feature = "test-utils"))]
use golem_common::model::InterruptKind;
use golem_common::model::caller::Caller;
use golem_common::model::entity::{
    EntityActivation, EntityInvocationScope, ExecutableTarget, FilesystemCapability,
    InvocationExecutionMode, OwnerRuntime,
};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::regions::DeletedRegions;
use golem_common::model::{AgentStatusRecord, OwnedAgentId};
use golem_service_base::error::worker_executor::{GolemSpecificWasmTrap, WorkerExecutorError};
use golem_service_base::model::component::Component as ComponentMetadata;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use tracing::{error, warn};
use wasmtime::component::{Component, Instance};
use wasmtime::{AsContext, AsContextMut, CallHook, Store, StoreMemory, UpdateDeadline};

fn resource_capacity_trap(
    agent_mode: golem_common::model::agent::AgentMode,
    error: golem_common::model::oplog::AgentError,
) -> wasmtime::Error {
    match resource_capacity_error(agent_mode, error) {
        WorkerExecutorError::Interrupted { kind } => kind.into(),
        error => error.into(),
    }
}

/// The stage of an instance creation that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstanceCreationStage {
    /// The component did not link against the imports of the executor.
    Link,
    /// The executor did not set up the Store or the memory accounting of the instance.
    Storage,
    /// The instantiation failed while the core initializer of the component ran, or the
    /// initializer did not finish its recorded durable calls.
    Initializer,
}

/// A failed instance creation: its stage, where the failure came from, and its error.
#[derive(Debug)]
pub(crate) struct InstanceCreationFailure {
    pub stage: InstanceCreationStage,
    pub provenance: FailureProvenance,
    pub error: WorkerExecutorError,
}

impl InstanceCreationFailure {
    /// A failure of the executor at `stage`.
    pub(crate) fn host(stage: InstanceCreationStage, error: WorkerExecutorError) -> Self {
        Self {
            stage,
            provenance: FailureProvenance::Host,
            error,
        }
    }
}

impl From<InstanceCreationFailure> for WorkerExecutorError {
    fn from(failure: InstanceCreationFailure) -> Self {
        failure.error
    }
}

/// The error that a failed instantiation of a Store of `runtime` reports as it is, or `None`
/// when it is a creation failure.
///
/// An interrupt passes through, so the worker is suspended instead of failed. For the primary
/// Store, a divergence of the core initializer from its recorded durable calls passes through
/// for the start to classify as a replay divergence. So does the agent error of an ephemeral
/// agent that a resource limit stops, or that sleeps too long, while its core initializer
/// runs: the start records it as it does after instantiation. Every other agent error, such
/// as an unavailable monthly policy, stays a creation failure, which the start retries.
fn instantiation_failure(
    runtime: &OwnerRuntime,
    error: &wasmtime::Error,
) -> Option<WorkerExecutorError> {
    use golem_common::model::oplog::AgentError;

    if let Some(kind) = interrupt_kind_in(error) {
        return Some(WorkerExecutorError::Interrupted { kind });
    }
    // A refused peer effect of a never-live agent keeps its type, so the start classifies it.
    if let Some(refused) = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<WorkerExecutorError>()
            .filter(|error| matches!(error, WorkerExecutorError::NeverLiveEffectRefused { .. }))
    }) {
        return Some(refused.clone());
    }
    match error.root_cause().downcast_ref::<WorkerExecutorError>() {
        Some(
            failed @ (WorkerExecutorError::UnexpectedOplogEntry { .. }
            | WorkerExecutorError::InvocationFailed {
                error:
                    AgentError::EphemeralCannotSuspend(_)
                    | AgentError::EphemeralFuelExhausted(_)
                    | AgentError::EphemeralSleepTooLong(_),
                ..
            }),
        ) if *runtime == OwnerRuntime::Agent => Some(failed.clone()),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LinearMemoryEnumerationError {
    Shared,
    Overflow,
}

/// Sums the unshared linear memories and the GC heap of the store. Golem accounts both the same
/// way, so this is the total that the memory tracker reconciles to.
pub(super) fn allocated_memory_bytes<T>(
    store: &Store<T>,
) -> Result<u64, LinearMemoryEnumerationError> {
    store.linear_memories().iter().try_fold(
        store.gc_heap_capacity() as u64,
        |allocated_bytes, memory| match memory {
            StoreMemory::Unshared(memory) => allocated_bytes
                .checked_add(memory.data_size(store) as u64)
                .ok_or(LinearMemoryEnumerationError::Overflow),
            StoreMemory::Shared(_) => Err(LinearMemoryEnumerationError::Shared),
        },
    )
}

struct StoreFuelGuard<Ctx: crate::workerctx::FuelManagement + 'static> {
    store: Option<ObservedPrimaryStore<Store<Ctx>>>,
}

impl<Ctx: crate::workerctx::FuelManagement + 'static> StoreFuelGuard<Ctx> {
    fn new(store: ObservedPrimaryStore<Store<Ctx>>) -> Self {
        Self { store: Some(store) }
    }

    fn settle(&mut self) {
        if let Some(store) = self.store.as_mut()
            && let Ok(current_fuel_level) = store.get_fuel()
        {
            store.data_mut().settle_fuel(current_fuel_level);
        }
    }

    fn into_inner(mut self) -> ObservedPrimaryStore<Store<Ctx>> {
        self.settle();
        self.store.take().unwrap()
    }

    fn into_data(self) -> ObservedPrimaryStore<Ctx> {
        self.into_inner().map(Store::into_data)
    }
}

impl<Ctx: crate::workerctx::FuelManagement + 'static> Deref for StoreFuelGuard<Ctx> {
    type Target = Store<Ctx>;

    fn deref(&self) -> &Self::Target {
        self.store.as_ref().unwrap()
    }
}

impl<Ctx: crate::workerctx::FuelManagement + 'static> DerefMut for StoreFuelGuard<Ctx> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.store.as_mut().unwrap()
    }
}

impl<Ctx: crate::workerctx::FuelManagement + 'static> Drop for StoreFuelGuard<Ctx> {
    fn drop(&mut self) {
        self.settle();
    }
}

/// The primary execution context. Only the Wasm variant owns a guest instance and Store.
pub enum PrimaryRuntime<Ctx: WorkerCtx> {
    Wasm {
        instance: Instance,
        store: PrimaryStore<Ctx>,
    },
    Host(HostPrimary<Ctx>),
}

/// Exclusive access to the context of a primary: no native work of an invocation shares it.
pub struct ExclusivePrimary<'a, Ctx>(&'a mut Ctx);

impl<Ctx> Deref for ExclusivePrimary<'_, Ctx> {
    type Target = Ctx;

    fn deref(&self) -> &Ctx {
        self.0
    }
}

impl<Ctx> DerefMut for ExclusivePrimary<'_, Ctx> {
    fn deref_mut(&mut self) -> &mut Ctx {
        self.0
    }
}

fn context_shared() -> WorkerExecutorError {
    WorkerExecutorError::runtime("native work of an invocation still shares the primary context")
}

/// A host primary keeps its context in a shared handle for its whole life. Native work of an
/// invocation shares the handle; the primary has exclusive access while it is the only holder.
pub struct HostPrimary<Ctx: WorkerCtx> {
    context: SharedDurableContext<Ctx>,
    state: HostState,
    deferred_failure: Option<Box<crate::durable_host::DeferredPrimaryFailure<Ctx>>>,
}

/// Whether native work of an invocation shares the context of a host primary.
enum HostState {
    Exclusive,
    Sharing {
        tasks: crate::worker::tasks::NativeReconstructionTasks,
        finalization: async_lock::Mutex<
            Option<futures::future::BoxFuture<'static, Result<(), WorkerExecutorError>>>,
        >,
        failure: Option<Box<WorkerExecutorError>>,
    },
}

impl<Ctx: WorkerCtx> HostPrimary<Ctx> {
    fn new(context: Ctx) -> Self {
        Self {
            context: SharedDurableContext::primary(context),
            state: HostState::Exclusive,
            deferred_failure: None,
        }
    }

    fn exclusive(&mut self) -> Result<&mut Ctx, WorkerExecutorError> {
        match self.state {
            HostState::Exclusive => self.context.exclusive().ok_or_else(context_shared),
            HostState::Sharing { .. } => Err(context_shared()),
        }
    }

    fn is_exclusive(&self) -> bool {
        matches!(self.state, HostState::Exclusive)
    }

    pub fn share(
        &mut self,
        finalization: impl Future<Output = Result<(), WorkerExecutorError>> + Send + 'static,
    ) -> Result<
        (
            SharedDurableContext<Ctx>,
            crate::worker::tasks::NativeReconstructionSpawner,
            crate::worker::tasks::NativeReconstructionMonitor,
        ),
        WorkerExecutorError,
    > {
        let worker_tasks = self.exclusive()?.get_public_state().worker().tasks.clone();
        let tasks = crate::worker::tasks::NativeReconstructionTasks::new(&worker_tasks)?;
        let result = (self.context.clone(), tasks.spawner(), tasks.monitor());
        self.state = HostState::Sharing {
            tasks,
            finalization: async_lock::Mutex::new(Some(Box::pin(finalization))),
            failure: None,
        };
        Ok(result)
    }

    pub async fn finish(&mut self) -> Result<(), WorkerExecutorError> {
        let HostState::Sharing {
            tasks,
            finalization,
            failure,
        } = &mut self.state
        else {
            return Ok(());
        };
        if let Some(error) = failure {
            return Err((**error).clone());
        }
        let result = async {
            use crate::durable_host::concurrent::DurableContext;
            let mut shared = self.context.clone();
            let mut finalization = finalization.lock().await;
            if let Some(pending) = finalization.as_mut() {
                shared.drain().await.map_err(|error| error.source)?;
                pending.await?;
                *finalization = None;
            }
            tasks.join_supervisors().await?;
            tasks.seal_and_drain().await?;
            crate::durable_host::tool::durability::finish_producer_disposals(&mut shared).await
        }
        .await;
        if let Err(error) = result {
            *failure = Some(Box::new(error.clone()));
            return Err(error);
        }
        if self.context.exclusive().is_none() {
            let error = WorkerExecutorError::runtime(
                "native primary context is still shared after helper joins",
            );
            *failure = Some(Box::new(error.clone()));
            return Err(error);
        }
        self.state = HostState::Exclusive;
        Ok(())
    }
}

impl<Ctx: WorkerCtx> PrimaryRuntime<Ctx> {
    pub fn deferred_failure_mut(
        &mut self,
    ) -> Option<&mut crate::durable_host::DeferredPrimaryFailure<Ctx>> {
        match self {
            Self::Host(host) => host.deferred_failure.as_deref_mut(),
            Self::Wasm { .. } => None,
        }
    }

    pub fn take_deferred_failure(
        &mut self,
    ) -> Option<Box<crate::durable_host::DeferredPrimaryFailure<Ctx>>> {
        match self {
            Self::Host(host) => host.deferred_failure.take(),
            Self::Wasm { .. } => None,
        }
    }

    pub fn retain_deferred_failure(
        &mut self,
        failure: crate::durable_host::DeferredPrimaryFailure<Ctx>,
    ) -> Result<(), WorkerExecutorError> {
        match self {
            Self::Host(host) if host.deferred_failure.is_none() => {
                host.deferred_failure = Some(Box::new(failure));
                Ok(())
            }
            _ => Err(WorkerExecutorError::runtime(
                "primary already retains an unsettled invocation",
            )),
        }
    }

    pub fn host(context: Ctx) -> Self {
        Self::Host(HostPrimary::new(context))
    }

    pub fn wasm(instance: Instance, store: Store<Ctx>) -> Self {
        Self::Wasm {
            instance,
            store: PrimaryStore::new(store),
        }
    }

    /// The guest instance and Store of a Wasm primary. A host primary has neither, so the
    /// caller fails the work that needs them.
    pub fn wasm_mut(
        &mut self,
    ) -> Result<(&mut Instance, &mut PrimaryStore<Ctx>), WorkerExecutorError> {
        match self {
            Self::Wasm { instance, store } => Ok((instance, store)),
            Self::Host(_) => Err(WorkerExecutorError::runtime(
                "a host primary has no guest instance to run",
            )),
        }
    }

    /// The context of a Wasm primary, for work that only a Wasm primary does.
    pub fn wasm_data(&self) -> Result<&Ctx, WorkerExecutorError> {
        match self {
            Self::Wasm { store, .. } => Ok(store.data()),
            Self::Host(_) => Err(WorkerExecutorError::runtime(
                "a host primary has no guest instance to run",
            )),
        }
    }

    /// Read access to the context while no native work of an invocation shares it. A host
    /// primary whose native invocation did not reclaim its context gives an error.
    pub fn exclusive_ref(&mut self) -> Result<&Ctx, WorkerExecutorError> {
        match self {
            Self::Wasm { store, .. } => Ok(store.data()),
            Self::Host(host) => host.exclusive().map(|ctx| &*ctx),
        }
    }

    /// Exclusive access to the context, as [`Self::exclusive_ref`]. Code that may run while
    /// native work shares the context uses [`Self::with_data`] instead.
    pub fn exclusive(&mut self) -> Result<ExclusivePrimary<'_, Ctx>, WorkerExecutorError> {
        match self {
            Self::Wasm { store, .. } => Ok(ExclusivePrimary(store.data_mut())),
            Self::Host(host) => host.exclusive().map(ExclusivePrimary),
        }
    }

    pub fn as_context(&self) -> &Self {
        self
    }

    pub fn as_context_mut(&mut self) -> &mut Self {
        self
    }

    pub fn is_exclusive(&self) -> bool {
        match self {
            Self::Wasm { .. } => true,
            Self::Host(host) => host.is_exclusive(),
        }
    }

    pub fn dispose(&mut self)
    where
        Ctx: crate::workerctx::FuelManagement,
    {
        if let Self::Wasm { store, .. } = self {
            store.dispose();
        }
    }
}

impl<Ctx: WorkerCtx> PrimaryRuntime<Ctx> {
    pub async fn run_protocol<T: Send, F: Future<Output = T> + Send>(
        &mut self,
        future: F,
    ) -> Result<T, WorkerExecutorError> {
        match self {
            Self::Wasm { store, .. } => store
                .run_concurrent(async move |_| future.await)
                .await
                .map_err(|error| WorkerExecutorError::runtime(error.to_string())),
            Self::Host(_) => Ok(future.await),
        }
    }

    pub fn with_data<R>(&mut self, f: impl FnOnce(&mut Ctx) -> R) -> R {
        match self {
            Self::Wasm { store, .. } => f(store.data_mut()),
            Self::Host(host) => host.context.with_worker_ctx(f),
        }
    }
}

/// A Wasm primary keeps its original host context after disposing a trapped Store.
pub struct PrimaryStore<Ctx: 'static> {
    state: Option<PrimaryStoreState<Ctx>>,
}

enum PrimaryStoreState<Ctx: 'static> {
    Resident(Store<Ctx>),
    Disposed(Ctx),
}

impl<Ctx: 'static> PrimaryStore<Ctx> {
    pub(super) fn new(store: Store<Ctx>) -> Self {
        Self {
            state: Some(PrimaryStoreState::Resident(store)),
        }
    }

    pub(super) fn data(&self) -> &Ctx {
        match self.state.as_ref().unwrap() {
            PrimaryStoreState::Resident(store) => store.data(),
            PrimaryStoreState::Disposed(context) => context,
        }
    }

    pub(super) fn data_mut(&mut self) -> &mut Ctx {
        match self.state.as_mut().unwrap() {
            PrimaryStoreState::Resident(store) => store.data_mut(),
            PrimaryStoreState::Disposed(context) => context,
        }
    }
}

impl<Ctx: crate::workerctx::FuelManagement + 'static> PrimaryStore<Ctx> {
    pub(super) fn dispose(&mut self) {
        self.state = self.state.take().map(|state| match state {
            PrimaryStoreState::Resident(mut store) => {
                if let Ok(current_fuel_level) = store.get_fuel() {
                    store.data_mut().settle_fuel(current_fuel_level);
                }
                PrimaryStoreState::Disposed(store.into_data())
            }
            state @ PrimaryStoreState::Disposed(_) => state,
        });
    }
}

impl<Ctx: 'static> Deref for PrimaryStore<Ctx> {
    type Target = Store<Ctx>;

    fn deref(&self) -> &Self::Target {
        match self.state.as_ref().unwrap() {
            PrimaryStoreState::Resident(store) => store,
            PrimaryStoreState::Disposed(_) => panic!("guest execution after Store disposal"),
        }
    }
}

impl<Ctx: 'static> DerefMut for PrimaryStore<Ctx> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self.state.as_mut().unwrap() {
            PrimaryStoreState::Resident(store) => store,
            PrimaryStoreState::Disposed(_) => panic!("guest execution after Store disposal"),
        }
    }
}

impl<Ctx: 'static> AsContext for PrimaryStore<Ctx> {
    type Data = Ctx;

    fn as_context(&self) -> wasmtime::StoreContext<'_, Ctx> {
        self.deref().as_context()
    }
}

impl<Ctx: 'static> AsContextMut for PrimaryStore<Ctx> {
    fn as_context_mut(&mut self) -> wasmtime::StoreContextMut<'_, Ctx> {
        self.deref_mut().as_context_mut()
    }
}

/// The durable execution stream shared by every Store belonging to one owner.
///
/// A replay generation owns its cursor and live wallet together. Stores attach to the installed
/// generation; cloning a [`ReplayState`] does not create another cursor over the same oplog.
pub struct OwnerExecution {
    replay_scratch: crate::services::agent_filesystem::ReplayScratch,
    owner_id: OwnedAgentId,
    suspension: Mutex<Arc<super::suspension::OwnerSuspension>>,
    /// The invocations with a host call in progress in a Store of this owner. It outlives a
    /// Store generation, so a wait on it sees the marks of the next one.
    pending_host_calls: Arc<super::invocation_loop::MarkedInvocations>,
    oplog: Arc<dyn Oplog>,
    generation: tokio::sync::RwLock<Option<OwnerReplayGeneration>>,
    card_interest_index: Arc<crate::services::card_interest::CardInterestIndex>,
    card_boundary: Arc<tokio::sync::Mutex<()>>,
    append_tasks: Arc<Mutex<Arc<RuntimeAppendTasks>>>,
    commit: Arc<OwnerCommitController>,
    lane: OwnerLane,
    file_locks: OwnerFileLocks,
    primary_tail_work: crate::durable_host::tail_work::TailWorkTracker,
    tool_operations: Arc<OwnerToolOperations>,
    #[cfg(any(test, feature = "test-utils"))]
    monotonic_clock_start_gate: Mutex<Option<Arc<ClockNowGate>>>,
}

struct OwnerReplayGeneration {
    replay: ReplayState,
    wallet: Arc<OwnerWallet>,
}

#[cfg(any(test, feature = "test-utils"))]
struct ClockNowGate {
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
    abort_as_restart: AtomicBool,
}

#[cfg(any(test, feature = "test-utils"))]
pub struct ClockNowGateHandle {
    entered: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<ClockNowGate>,
}

#[cfg(any(test, feature = "test-utils"))]
impl ClockNowGateHandle {
    pub async fn entered(&mut self) {
        (&mut self.entered)
            .await
            .expect("clock now gate was dropped without firing");
    }

    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }

    pub fn abort_as_restart(&self) {
        self.gate.abort_as_restart.store(true, Ordering::Release);
        self.release();
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl Drop for ClockNowGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

impl OwnerExecution {
    pub(crate) fn new(
        replay_scratch: crate::services::agent_filesystem::ReplayScratch,
        owner_id: OwnedAgentId,
        oplog: Arc<dyn Oplog>,
        commit: Arc<OwnerCommitController>,
        card_boundary: Arc<tokio::sync::Mutex<()>>,
        append_tasks: Arc<Mutex<Arc<RuntimeAppendTasks>>>,
        card_interest_index: Arc<crate::services::card_interest::CardInterestIndex>,
    ) -> Self {
        let lane = OwnerLane::new(owner_id.clone());
        let primary_tail_work = crate::durable_host::tail_work::TailWorkTracker::new();
        Self {
            replay_scratch,
            owner_id,
            suspension: Mutex::new(super::suspension::OwnerSuspension::new()),
            pending_host_calls: Arc::default(),
            oplog,
            generation: tokio::sync::RwLock::new(None),
            card_interest_index,
            card_boundary,
            append_tasks,
            commit,
            lane,
            file_locks: OwnerFileLocks::default(),
            tool_operations: OwnerToolOperations::new(),
            primary_tail_work,
            #[cfg(any(test, feature = "test-utils"))]
            monotonic_clock_start_gate: Mutex::new(None),
        }
    }

    pub fn owner_id(&self) -> &OwnedAgentId {
        &self.owner_id
    }

    pub(crate) fn suspension(&self) -> Arc<super::suspension::OwnerSuspension> {
        self.suspension.lock().unwrap().clone()
    }

    pub(in crate::worker) fn pending_host_calls(
        &self,
    ) -> &Arc<super::invocation_loop::MarkedInvocations> {
        &self.pending_host_calls
    }

    pub fn oplog(&self) -> Arc<dyn Oplog> {
        self.oplog.clone()
    }

    pub fn lane(&self) -> OwnerLane {
        self.lane.clone()
    }

    pub fn file_locks(&self) -> &OwnerFileLocks {
        &self.file_locks
    }

    pub fn tool_operation_metadata(&self) -> crate::durable_host::tool::ToolOperationSetMetadata {
        self.tool_operations.metadata()
    }

    pub(crate) fn tool_operations(&self) -> Arc<OwnerToolOperations> {
        self.tool_operations.clone()
    }

    pub(crate) fn primary_tail_work_tracker(
        &self,
    ) -> crate::durable_host::tail_work::TailWorkTracker {
        self.primary_tail_work.clone()
    }

    /// Installs a fresh owner replay cursor. Lifecycle recovery uses the returned cursor through
    /// [`Self::replay`]; exposing the installation step also lets integration tests reconstruct
    /// transient entity Stores without inventing a persistent child runtime.
    pub async fn install_replay_generation(
        &self,
        deleted_regions: DeletedRegions,
        initial_snapshot_skip_end: Option<OplogIndex>,
    ) -> Result<(), WorkerExecutorError> {
        let old_append_tasks = self.append_tasks.lock().unwrap().clone();
        old_append_tasks.seal_and_wait().await;
        let boundary = self.card_boundary.clone().lock_owned().await;
        self.commit(CommitLevel::Always).await?;
        let status = self.commit.repaired_status().await?;
        let baseline = self.wallet().await?.baseline.reselect(
            self.oplog.as_ref(),
            &status,
            initial_snapshot_skip_end,
        )?;
        let overlap = self
            .generation
            .read()
            .await
            .as_ref()
            .map_or(ReplayOverlap::SERIAL, |generation| {
                generation.replay.overlap()
            });
        self.install_replay_generation_locked(
            deleted_regions,
            initial_snapshot_skip_end,
            baseline,
            status,
            self.wallet().await?.tasks.clone(),
            overlap,
            &boundary,
        )
        .await
    }

    pub(crate) async fn install_replay_generation_locked(
        &self,
        deleted_regions: DeletedRegions,
        initial_snapshot_skip_end: Option<OplogIndex>,
        baseline: WalletBaseline,
        status: Arc<AgentStatusRecord>,
        tasks: super::tasks::WorkerTasks,
        overlap: ReplayOverlap,
        _boundary: &tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(), WorkerExecutorError> {
        if let Some(generation) = self.generation.read().await.as_ref() {
            generation.replay.ensure_reconstruction_claims_empty()?;
        }
        let append_tasks = Arc::new(RuntimeAppendTasks::default());
        let wallet = OwnerWallet::new(
            baseline,
            append_tasks.clone(),
            tasks,
            self.card_boundary.clone(),
            self.card_interest_index.clone(),
        )
        .await?;
        self.tool_operations.join_owner_failure_cleanup().await?;
        self.tool_operations.begin_generation()?;
        let horizon = status.oplog_idx;
        let mut generation = self.generation.write().await;
        wallet.activate_interest().await;
        if let Some(old) = generation.as_ref() {
            old.wallet.retire();
        }
        let replay = ReplayState::new_for_owner(
            Some(self.replay_scratch.clone()),
            self.owner_id.clone(),
            self.oplog.clone(),
            deleted_regions,
            initial_snapshot_skip_end,
            self.tool_operations.clone(),
            horizon,
            Some(wallet.clone()),
            status.never_live,
            overlap,
        )
        .await
        .inspect_err(|_| wallet.retire())?;
        replay
            .install_entity_replay_progress(&status, horizon)
            .await
            .inspect_err(|_| wallet.retire())?;
        *generation = Some(OwnerReplayGeneration { replay, wallet });
        *self.append_tasks.lock().unwrap() = append_tasks;
        // The reconstructed Store runs no invocation until its loop begins one.
        self.primary_tail_work.end_invocation();
        // Observation state follows the existing replay generation. Old Store callbacks retain
        // the old coordinator and cannot alter eligibility of the reconstructed generation.
        *self.suspension.lock().unwrap() = super::suspension::OwnerSuspension::new();
        Ok(())
    }

    /// Claims a staged entity boundary through the production replay claim path.
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_claim_entity_boundary(
        &self,
        parent: OplogIndex,
    ) -> Result<crate::durable_host::TestEntityBoundaryClaim, WorkerExecutorError> {
        use crate::durable_host::replay_state::{ReplayStartClaimOutcome, StartClaim};
        use golem_common::model::oplog::{DurableFunctionType, host_functions::HostFunctionName};
        match self
            .replay()
            .await?
            .claim_start_or_replay_end(StartClaim::tool_invocation(
                &HostFunctionName::GolemEntityInvoke,
                &HostFunctionName::GolemToolInvocationRejected,
                &DurableFunctionType::WriteLocal,
                parent,
            ))
            .await?
        {
            ReplayStartClaimOutcome::Claimed { handle, .. } => {
                Ok(crate::durable_host::TestEntityBoundaryClaim(handle))
            }
            _ => Err(WorkerExecutorError::runtime(
                "expected a staged entity boundary",
            )),
        }
    }

    /// Settles a staged claim with the production terminal resolver, retaining its fence.
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn test_settle_entity_boundary(
        &self,
        mut handle: crate::durable_host::TestEntityBoundaryClaim,
    ) -> Result<(), WorkerExecutorError> {
        let mut reconstruction = handle
            .0
            .take_historical_reconstruction()
            .expect("entity reconstruction claim");
        reconstruction.body_settled();
        self.replay()
            .await?
            .await_resolution_outcome(handle.0)
            .await?;
        drop(reconstruction);
        Ok(())
    }

    /// The wallet pin an invocation admitted now records: the current wallet's identity,
    /// generation and cards.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn test_current_wallet_pin(
        &self,
    ) -> Result<golem_common::model::card::InvocationWalletPin, WorkerExecutorError> {
        use golem_common::model::card::{InvocationWalletPin, WalletVersionToken};
        let wallet = self.wallet().await?.snapshot();
        Ok(InvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: wallet.wallet_id_hash,
                generation: wallet.generation,
            },
            pinned_card_ids: wallet.cards.keys().copied().collect(),
            scope_card_id: None,
        })
    }

    /// Replays the `AgentInvocationStarted` at `anchor` through the production reader, as the
    /// primary Store does before it replays the invocation.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn test_replay_invocation_started(
        &self,
        anchor: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        match self
            .replay()
            .await?
            .get_oplog_entry_agent_invocation_started()
            .await?
        {
            Some(started) if started.oplog_index == anchor => Ok(()),
            other => Err(WorkerExecutorError::runtime(format!(
                "expected to replay the AgentInvocationStarted at {anchor}, got {:?}",
                other.map(|started| started.oplog_index)
            ))),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) async fn replay(&self) -> Result<ReplayState, WorkerExecutorError> {
        self.generation
            .read()
            .await
            .as_ref()
            .map(|generation| generation.replay.clone())
            .ok_or_else(|| {
                WorkerExecutorError::runtime(format!(
                    "Owner execution for {} has no active replay generation",
                    self.owner_id
                ))
            })
    }

    pub(crate) async fn wallet(&self) -> Result<Arc<OwnerWallet>, WorkerExecutorError> {
        self.generation
            .read()
            .await
            .as_ref()
            .map(|generation| generation.wallet.clone())
            .ok_or_else(|| WorkerExecutorError::runtime("owner wallet generation is not installed"))
    }

    pub(crate) async fn replay_and_wallet(
        &self,
    ) -> Result<(ReplayState, Arc<OwnerWallet>), WorkerExecutorError> {
        self.generation
            .read()
            .await
            .as_ref()
            .map(|generation| (generation.replay.clone(), generation.wallet.clone()))
            .ok_or_else(|| WorkerExecutorError::runtime("owner replay generation is not installed"))
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn test_replay_is_live(&self) -> Result<bool, WorkerExecutorError> {
        Ok(self.replay().await?.is_live_published())
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn test_pending_card_derivation(
        &self,
        card_id: golem_common::model::card::CardId,
    ) -> Result<
        (
            OplogIndex,
            OplogIndex,
            Option<(golem_common::model::card::StoredCard, u64)>,
        ),
        WorkerExecutorError,
    > {
        let replay = self.replay().await?;
        let pending = replay.pending_card_derivation(card_id).await;
        Ok((
            replay.replay_target(),
            replay.last_replayed_index(),
            pending,
        ))
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn test_replay_is_settling(&self) -> Result<bool, WorkerExecutorError> {
        Ok(self.replay().await?.test_is_settling())
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn test_wait_for_tool_owner_failure(
        &self,
    ) -> crate::durable_host::tool::ToolOperationSetMetadata {
        self.tool_operations.wait_for_owner_failure().await;
        self.tool_operation_metadata()
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn test_gate_next_monotonic_clock_start(&self) -> ClockNowGateHandle {
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let gate = Arc::new(ClockNowGate {
            entered: Mutex::new(Some(entered_tx)),
            release: tokio::sync::Semaphore::new(0),
            abort_as_restart: AtomicBool::new(false),
        });
        *self.monotonic_clock_start_gate.lock().unwrap() = Some(gate.clone());
        ClockNowGateHandle { entered, gate }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) async fn test_after_monotonic_clock_start(&self) -> Result<(), InterruptKind> {
        let gate = self.monotonic_clock_start_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            // The gate is entered from inside a host call, where the fence surfaces as the
            // interrupt that gives the agent up; a transient storage failure is fatal here as
            // everywhere else.
            match self.oplog.commit(CommitLevel::Always).await {
                Ok(_) => {}
                Err(crate::services::oplog::OplogError::Fenced(_)) => {
                    return Err(InterruptKind::ShardLost);
                }
                Err(error) => panic!("oplog write: {error}"),
            }
            if let Some(entered) = gate.entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            gate.release
                .acquire()
                .await
                .expect("clock Start gate closed")
                .forget();
            if gate.abort_as_restart.load(Ordering::Acquire) {
                return Err(InterruptKind::Restart);
            }
        }
        Ok(())
    }

    pub async fn commit(&self, level: CommitLevel) -> Result<OplogIndex, OplogRefusal> {
        self.commit.commit_and_update_state(level).await
    }

    pub async fn request_entity_cancel(
        &self,
        scope: golem_common::model::InvocationCancelScope,
        requests: Arc<super::cancel_requests::CancelRequests>,
    ) -> Result<(), WorkerExecutorError> {
        self.commit.request_entity_cancel(scope, requests).await
    }
}

pub(crate) struct StoreFuelReservationPublication {
    generation: Arc<Mutex<Option<u64>>>,
    transaction: Arc<Mutex<()>>,
}

impl StoreFuelReservationPublication {
    pub(crate) fn update<R>(&self, update: impl FnOnce() -> (R, Option<u64>)) -> R {
        let _transaction = self.transaction.lock().unwrap();
        let (result, generation) = update();
        *self.generation.lock().unwrap() = generation;
        result
    }
}

/// Owner-scoped runtime resources reused by primary and entity Store construction.
pub struct OwnerRuntimeResources {
    resource_limits: Arc<AtomicResourceEntry>,
    execution_status: Arc<std::sync::RwLock<ExecutionStatus>>,
    // This weak lifecycle handle lets entity Stores attach during reconstruction or residence
    // without sharing or owning the AgentFilesystem itself.
    filesystem_generation: Mutex<Option<FilesystemGenerationHandle>>,
    fuel_reservations: Mutex<Vec<Weak<Mutex<Option<u64>>>>>,
    fuel_transaction: Arc<Mutex<()>>,
    usage_flushers: Mutex<Vec<Weak<dyn ResourceUsageFlusher>>>,
}

impl OwnerRuntimeResources {
    pub(crate) fn new(
        resource_limits: Arc<AtomicResourceEntry>,
        execution_status: Arc<std::sync::RwLock<ExecutionStatus>>,
    ) -> Self {
        Self {
            resource_limits,
            execution_status,
            filesystem_generation: Mutex::new(None),
            fuel_reservations: Mutex::new(Vec::new()),
            fuel_transaction: Arc::new(Mutex::new(())),
            usage_flushers: Mutex::new(Vec::new()),
        }
    }

    pub fn resource_limits(&self) -> Arc<AtomicResourceEntry> {
        self.resource_limits.clone()
    }

    pub fn execution_status(&self) -> Arc<std::sync::RwLock<ExecutionStatus>> {
        self.execution_status.clone()
    }

    pub(crate) fn register_store_fuel_reservation(&self) -> StoreFuelReservationPublication {
        let _transaction = self.fuel_transaction.lock().unwrap();
        let generation = Arc::new(Mutex::new(None));
        self.fuel_reservations
            .lock()
            .unwrap()
            .push(Arc::downgrade(&generation));
        StoreFuelReservationPublication {
            generation,
            transaction: self.fuel_transaction.clone(),
        }
    }

    /// Registers a weak usage producer without retaining its resources.
    pub fn register_resource_usage_flusher(&self, flusher: Weak<dyn ResourceUsageFlusher>) {
        let mut registered = self.usage_flushers.lock().unwrap();
        registered.retain(|entry| entry.strong_count() > 0);
        if flusher.strong_count() > 0
            && !registered.iter().any(|entry| Weak::ptr_eq(entry, &flusher))
        {
            registered.push(flusher);
        }
    }

    pub(crate) fn settle_resource_usage(&self) {
        let flushers = {
            let mut registered = self.usage_flushers.lock().unwrap();
            let flushers: Vec<_> = registered.iter().filter_map(Weak::upgrade).collect();
            registered.retain(|entry| entry.strong_count() > 0);
            flushers
        };
        for flusher in flushers {
            flusher.flush_usage();
        }
    }

    pub fn with_monthly_capacity<R>(
        &self,
        mode: golem_common::model::agent::AgentMode,
        read: impl FnOnce(MonthlyCapacity) -> R,
    ) -> R {
        let _transaction = self.fuel_transaction.lock().unwrap();
        let mut reservations = self.fuel_reservations.lock().unwrap();
        let mut generation = None;
        let mut unreserved = false;
        reservations.retain(|reservation| {
            let Some(reservation) = reservation.upgrade() else {
                return false;
            };
            match *reservation.lock().unwrap() {
                Some(value) => {
                    generation = Some(generation.map_or(value, |old: u64| old.min(value)))
                }
                None => unreserved = true,
            }
            true
        });
        self.resource_limits.with_monthly_capacity(
            mode,
            if unreserved { None } else { generation },
            read,
        )
    }

    pub(crate) fn activate_filesystem_generation(&self, generation: FilesystemGenerationHandle) {
        *self.filesystem_generation.lock().unwrap() = Some(generation);
    }

    pub(crate) fn filesystem_generation_handle(
        &self,
    ) -> Result<FilesystemGenerationHandle, WorkerExecutorError> {
        self.filesystem_generation
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| {
                WorkerExecutorError::runtime("Owner filesystem has no active generation")
            })
    }

    pub(crate) fn fence_filesystem_generation(&self) {
        self.filesystem_generation.lock().unwrap().take();
    }
}

/// Shared Store-driving layer used by the primary Worker and transient entity instances.
pub struct InstanceHost<Ctx: WorkerCtx> {
    owner_id: OwnedAgentId,
    runtime: OwnerRuntime,
    executable: ExecutableTarget,
    filesystem: FilesystemCapability,
    owner_execution: Arc<OwnerExecution>,
    owner_resources: Arc<OwnerRuntimeResources>,
    owner: Weak<Worker<Ctx>>,
    slot: Option<Arc<EntitySlot>>,
    activation: Option<Arc<EntityActivation>>,
    owner_component_metadata: Option<Arc<ComponentMetadata>>,
    release_scope: Option<crate::metrics::resource_release::ReleaseScope>,
}

impl<Ctx: WorkerCtx> InstanceHost<Ctx> {
    pub(crate) fn new(
        owner: &Arc<Worker<Ctx>>,
        runtime: OwnerRuntime,
        executable: ExecutableTarget,
    ) -> Result<Self, WorkerExecutorError> {
        if runtime != OwnerRuntime::Agent {
            return Err(WorkerExecutorError::runtime(
                "Entity instance hosts require a pinned activation and entity slot",
            ));
        }
        if runtime == OwnerRuntime::Agent && Some(executable.component_id) != owner.component_id() {
            return Err(WorkerExecutorError::runtime(
                "Primary instance executable must be the owner's component",
            ));
        }
        Ok(Self {
            owner_id: owner.owned_agent_id().clone(),
            runtime,
            executable,
            filesystem: FilesystemCapability::Capable,
            owner_execution: owner.owner_execution(),
            owner_resources: owner.owner_runtime_resources(),
            owner: Arc::downgrade(owner),
            slot: None,
            activation: None,
            owner_component_metadata: None,
            release_scope: Some(owner.release_scope()),
        })
    }

    pub(crate) fn new_entity(
        owner: &Arc<Worker<Ctx>>,
        activation: &EntityActivation,
        slot: Arc<EntitySlot>,
        owner_component_metadata: Option<Arc<ComponentMetadata>>,
    ) -> Result<Self, WorkerExecutorError> {
        let executable = activation.executable_opt().ok_or_else(|| {
            WorkerExecutorError::runtime(
                "Component instance hosts cannot be constructed for native activations",
            )
        })?;
        if slot.entity_id().owner_id() != owner.owned_agent_id() {
            return Err(WorkerExecutorError::runtime(
                "Entity slot does not belong to the instance owner",
            ));
        }
        Ok(Self {
            owner_id: owner.owned_agent_id().clone(),
            runtime: OwnerRuntime::Entity(slot.entity().clone()),
            executable: executable.clone(),
            filesystem: activation.filesystem(),
            owner_execution: owner.owner_execution(),
            owner_resources: owner.owner_runtime_resources(),
            owner: Arc::downgrade(owner),
            slot: Some(slot),
            activation: Some(Arc::new(activation.clone())),
            owner_component_metadata,
            release_scope: None,
        })
    }

    pub fn owner_id(&self) -> &OwnedAgentId {
        &self.owner_id
    }

    pub fn runtime(&self) -> &OwnerRuntime {
        &self.runtime
    }

    pub fn executable(&self) -> &ExecutableTarget {
        &self.executable
    }

    pub fn filesystem(&self) -> FilesystemCapability {
        self.filesystem
    }

    pub fn owner_execution(&self) -> Arc<OwnerExecution> {
        self.owner_execution.clone()
    }

    pub fn owner_resources(&self) -> Arc<OwnerRuntimeResources> {
        self.owner_resources.clone()
    }

    pub(crate) fn owner(&self) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError> {
        self.owner.upgrade().ok_or_else(|| {
            WorkerExecutorError::runtime(format!(
                "Owner {} was dropped while constructing an instance",
                self.owner_id
            ))
        })
    }

    /// Resolves the executable pinned by this host. Entity hosts can point at a component and
    /// revision unrelated to the owner's routing component.
    pub async fn activate(&self) -> Result<(Component, ComponentMetadata), WorkerExecutorError> {
        let owner = self.owner()?;
        owner
            .component_service()
            .get(
                &owner.engine(),
                self.executable.component_id,
                self.executable.component_revision,
            )
            .await
    }

    pub(crate) fn create_store(
        &self,
        context: Ctx,
    ) -> Result<ObservedPrimaryStore<Store<Ctx>>, WorkerExecutorError> {
        let owner = self.owner()?;
        let engine = owner.engine();
        let mut store = ObservedPrimaryStore::new(&engine, context, self.release_scope.as_ref());
        let guest_imports = store.data().durable_ctx().guest_imports.clone();
        let attribution = store.data().durable_ctx().attribution.clone();
        let runtime = super::suspension::RuntimeStore::with_guest_imports(
            self.owner_execution.suspension(),
            guest_imports.clone(),
            attribution.clone(),
            self.owner_execution.pending_host_calls.clone(),
        );
        store.data_mut().durable_ctx_mut().runtime_suspension = Some(runtime.clone());
        store
            .as_context_mut()
            .set_runtime_observer(runtime)
            .map_err(anyhow::Error::from)?;
        store.as_context_mut().task_group_hook(attribution.hook());
        let fuel_metering = store.data().fuel_metering_enabled();
        store.call_hook(move |mut store, boundary| {
            // Wasmtime reports the import's runtime activity right after `CallingHost`, before
            // the import's host code runs; see `GuestImportNumbering`.
            match boundary {
                CallHook::CallingHost => {
                    let invocation = attribution.resolve();
                    if invocation.is_none() {
                        error!(
                            agent_id = %store.data().agent_id(),
                            "A guest host call has no attributed invocation"
                        );
                    }
                    // The export's return, which the export future's waker signals inside
                    // `task.return`, cuts off the invocation's scope card at its next host call.
                    // A call made before keeps the authority it was made with.
                    let before_cut_off = store
                        .data_mut()
                        .durable_ctx_mut()
                        .host_call_made_before_cut_off(invocation);
                    attribution.mark_next_import_before_cut_off(before_cut_off);
                    let custom_invocation_scope = store
                        .as_context()
                        .guest_task_context::<GuestTaskContext>()?
                        .as_deref()
                        .and_then(GuestTaskContext::current);
                    guest_imports.number_next_import(
                        store
                            .data()
                            .durable_ctx()
                            .guest_import_numbering(custom_invocation_scope),
                    );
                }
                CallHook::ReturningFromHost => guest_imports.host_call_returned(),
                CallHook::CallingWasm | CallHook::ReturningFromWasm => {}
            }
            if fuel_metering {
                let current = store.as_context().get_fuel()?;
                if store
                    .data_mut()
                    .observe_fuel_execution(current, boundary.exiting_host())
                {
                    store.set_epoch_deadline(0);
                }
            }
            Ok(())
        });
        store.set_epoch_deadline(0);
        store.epoch_deadline_callback(move |mut store| {
            let current_level = store.as_context().get_fuel().unwrap_or(0);
            let data_mut = store.data_mut();
            if let Err(error) = data_mut.ensure_fuel(current_level) {
                warn!(error = ?error, "Resource capacity check failed");
                return Err(resource_capacity_trap(data_mut.agent_mode(), error));
            }

            match data_mut.check_interrupt() {
                Some(kind) => Err(kind.into()),
                None => Ok(UpdateDeadline::YieldCustom(
                    1,
                    tokio::task::yield_now().boxed(),
                )),
            }
        });
        store
            .set_fuel(u64::MAX)
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        store.limiter_async(|ctx| ctx.resource_limiter());
        Ok(store)
    }

    pub(crate) async fn instantiate(
        &self,
        context: Ctx,
        component: &Component,
    ) -> Result<HostedInstance<Ctx>, InstanceCreationFailure> {
        use InstanceCreationStage as Stage;

        let owner = self
            .owner()
            .map_err(|error| InstanceCreationFailure::host(Stage::Storage, error))?;
        let mut store = StoreFuelGuard::new(
            self.create_store(context)
                .map_err(|error| InstanceCreationFailure::host(Stage::Storage, error))?,
        );

        let linker = (*owner.linker()).clone();
        let instance_pre = linker.instantiate_pre(component).map_err(|error| {
            InstanceCreationFailure::host(Stage::Link, self.creation_error(error.into()))
        })?;
        // Instantiation runs the core initializer under the invocation the Store is created for:
        // the entity invocation of an entity Store, and no invocation for a fresh primary Store.
        let attribution = store.data().durable_ctx().attribution.clone();
        let invocation_key = store.data().durable_ctx().invocation_key();
        let instance = attribution
            .instantiating(invocation_key, instance_pre.instantiate_async(&mut *store))
            .await
            .map_err(|error| {
                let provenance = crate::worker::invocation::failure_provenance(&error);
                let error = match instantiation_failure(&self.runtime, &error) {
                    Some(failure) => failure,
                    None if error.root_cause().is::<wasmtime::GcHeapOutOfMemory<()>>()
                        || matches!(
                            error.root_cause().downcast_ref::<GolemSpecificWasmTrap>(),
                            Some(
                                GolemSpecificWasmTrap::WorkerExceededMemoryLimit
                                    | GolemSpecificWasmTrap::WorkerOutOfMemory
                            )
                        ) =>
                    {
                        let error = store
                            .data()
                            .durable_ctx()
                            .linear_memory_tracker()
                            .annotate_gc_heap_error(error);
                        crate::model::TrapType::from_error::<Ctx>(
                            &error.into(),
                            OplogIndex::INITIAL,
                            store.data().agent_mode(),
                        )
                        .as_golem_error("")
                        .expect("memory exhaustion must classify as a memory failure")
                    }
                    None => self.creation_error(error.into()),
                };
                InstanceCreationFailure {
                    stage: Stage::Initializer,
                    provenance,
                    error,
                }
            })?;

        let current_level = store.get_fuel().unwrap_or(0);
        let agent_mode = store.data().agent_mode();
        if let Err(error) = store.data_mut().ensure_fuel(current_level) {
            return Err(InstanceCreationFailure::host(
                Stage::Initializer,
                resource_capacity_error(agent_mode, error),
            ));
        }

        Ok(HostedInstance {
            instance,
            store,
            runtime: self.runtime.clone(),
            executable: self.executable.clone(),
            filesystem: self.filesystem,
            owner_id: self.owner_id.clone(),
            slot: self.slot.clone(),
            _component_charge: None,
        })
    }

    pub(super) async fn reconcile_linear_memories(
        &self,
        hosted: &mut HostedInstance<Ctx>,
    ) -> Result<(), WorkerExecutorError> {
        let owner = self.owner()?;
        let durable = hosted.store.data().durable_ctx();
        let tracker = durable.linear_memory_tracker();
        let limit = durable.max_linear_memory_size();
        let allocated_bytes =
            allocated_memory_bytes(&hosted.store).map_err(|error| match error {
                LinearMemoryEnumerationError::Shared => super::shared_linear_memory_error(&owner),
                LinearMemoryEnumerationError::Overflow => {
                    WorkerExecutorError::runtime("linear-memory allocation total overflowed")
                }
            })?;

        let required_grant_bytes = tracker.reconciliation_grant_bytes(allocated_bytes);
        if required_grant_bytes > limit {
            return Err(WorkerExecutorError::worker_creation_failed(
                self.owner_id.agent_id(),
                format!(
                    "Linear memories require {required_grant_bytes} bytes, exceeding the per-worker limit of {limit} bytes"
                ),
            ));
        }

        let retained_grant = tracker.retained_growth_grant();
        let grant_is_tracked = retained_grant.lock().unwrap().is_tracked();
        let granted_bytes = tracker.reserved_bytes();
        if grant_is_tracked && required_grant_bytes > granted_bytes {
            let additional_grant = owner
                .active_agents()
                .acquire_memory(required_grant_bytes - granted_bytes)
                .await;
            retained_grant.lock().unwrap().merge(additional_grant);
        }

        if self.runtime == OwnerRuntime::Agent {
            owner
                .memory_limit_interrupt_queued
                .store(false, Ordering::Release);
        }

        if self.runtime == OwnerRuntime::Agent {
            // Join any earlier baseline and commit the residual before exposing the instance.
            owner
                .finalize_instantiation_memory(&tracker, allocated_bytes)
                .await?;
        } else {
            tracker.reconcile(allocated_bytes, std::time::Instant::now());
        }
        // Preparation keeps the replay reservation floor and shrinks after reconciliation's
        // quota callbacks and grant merge. Preserve the pre-merge tracked decision: merging
        // can adopt a controller, while shrinking an inert grant changes its historical bytes.
        if grant_is_tracked {
            retained_grant
                .lock()
                .unwrap()
                .shrink_to(required_grant_bytes);
        }
        crate::metrics::wasm::record_worker_allocated_linear_memory(allocated_bytes);

        Ok(())
    }

    pub async fn instantiate_entity(&self) -> Result<HostedInstance<Ctx>, WorkerExecutorError> {
        let (filesystem, _) = self.create_entity_filesystem()?;
        self.instantiate_entity_with_scope(None, filesystem).await
    }

    pub async fn instantiate_entity_scoped(
        &self,
        scope: &EntityInvocationScope,
        caller: Caller,
    ) -> Result<HostedInstance<Ctx>, WorkerExecutorError> {
        let (filesystem, _) = self.create_entity_filesystem()?;
        self.instantiate_entity_with_scope(
            Some((scope, EntityCallIdentity::new(caller))),
            filesystem,
        )
        .await
    }

    pub(crate) fn create_entity_filesystem(
        &self,
    ) -> Result<
        (
            FilesystemGenerationHandle,
            crate::services::agent_filesystem::FilesystemInvocation,
        ),
        WorkerExecutorError,
    > {
        Ok(self
            .owner_resources
            .filesystem_generation_handle()?
            .for_invocation())
    }

    /// Starts the component in a new entity Store. With `invocation`, the Store first installs
    /// the entity invocation and the identity of its call, so that code which runs while the
    /// component starts runs under that invocation, reads its caller and calls out as it.
    pub(crate) async fn instantiate_entity_with_scope(
        &self,
        invocation: Option<(&EntityInvocationScope, EntityCallIdentity)>,
        filesystem: FilesystemGenerationHandle,
    ) -> Result<HostedInstance<Ctx>, WorkerExecutorError> {
        let scope = invocation.as_ref().map(|(scope, _)| *scope);
        if !matches!(&self.runtime, OwnerRuntime::Entity(_)) {
            return Err(WorkerExecutorError::runtime(
                "Entity instantiation requires an entity instance host",
            ));
        }
        if let Some(scope) = scope {
            let OwnerRuntime::Entity(entity) = &self.runtime else {
                unreachable!("validated above")
            };
            if scope.owner_id() != &self.owner_id
                || scope.invocation_id().entity() != entity
                || scope.activation().executable_opt() != Some(&self.executable)
                || scope.activation().filesystem() != self.filesystem
            {
                return Err(WorkerExecutorError::runtime(
                    "Entity invocation scope does not match its instance host",
                ));
            }
        }
        let owner = self.owner()?;
        let (component, component_metadata) = self.activate().await?;
        let component_charge = owner
            .active_agents()
            .acquire_component_charge(
                component_metadata.id,
                component_metadata.revision,
                component_metadata.component_size,
            )
            .await;
        let authority_wallet = match scope {
            Some(scope) => scope.authority_wallet().to_vec(),
            None => owner.get_wallet_cards().await?,
        };
        let mut context = owner
            .create_entity_context(
                self.runtime.clone(),
                scope
                    .map(EntityInvocationScope::mode)
                    .unwrap_or(InvocationExecutionMode::Live),
                self.filesystem,
                crate::workerctx::WorkerCtxExecutable::Component(Box::new(component_metadata)),
                self.activation
                    .clone()
                    .expect("Entity instance host must pin its activation"),
                self.owner_component_metadata.clone(),
                authority_wallet,
                scope.map(|scope| scope.invocation_id().start_index()),
                filesystem,
            )
            .await?;
        if let Some((scope, identity)) = invocation {
            context.set_entity_invocation_scope(Some((scope.clone(), identity)))?;
        }
        let mut hosted = self.instantiate(context, &component).await?;
        self.reconcile_linear_memories(&mut hosted).await?;
        hosted._component_charge = Some(component_charge);
        Ok(hosted)
    }

    fn creation_error(&self, error: anyhow::Error) -> WorkerExecutorError {
        WorkerExecutorError::worker_creation_failed(
            self.owner_id.agent_id(),
            format!(
                "Failed to instantiate {} executable {}@{}: {error:#}",
                match &self.runtime {
                    OwnerRuntime::Agent => "primary",
                    OwnerRuntime::Entity(entity) =>
                        return WorkerExecutorError::worker_creation_failed(
                            self.owner_id.agent_id(),
                            format!(
                                "Failed to instantiate entity {entity} executable {}@{}: {error:#}",
                                self.executable.component_id, self.executable.component_revision
                            ),
                        ),
                },
                self.executable.component_id,
                self.executable.component_revision
            ),
        )
    }
}

/// One instantiated component and its private Store.
pub struct HostedInstance<Ctx: WorkerCtx> {
    instance: Instance,
    store: StoreFuelGuard<Ctx>,
    runtime: OwnerRuntime,
    executable: ExecutableTarget,
    filesystem: FilesystemCapability,
    owner_id: OwnedAgentId,
    slot: Option<Arc<EntitySlot>>,
    _component_charge: Option<WorkerComponentCharge>,
}

pub trait EntityInvocationBody<Ctx: WorkerCtx, R>: Send + 'static {
    fn invoke<'a>(
        self,
        instance: &'a Instance,
        store: &'a mut Store<Ctx>,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        super::entity_invocation::EntityBodyOutcome<R>,
                        WorkerExecutorError,
                    >,
                > + Send
                + 'a,
        >,
    >;

    /// The identity of the call that this body runs: its caller, and the tool that the body
    /// wraps when it runs a middleware layer.
    fn call_identity(&self) -> EntityCallIdentity;
}

/// A body given as a closure, with the caller of its call.
pub(crate) struct ClosureEntityInvocationBody<F>(pub(crate) Caller, pub(crate) F);

impl<Ctx, R, F> EntityInvocationBody<Ctx, R> for ClosureEntityInvocationBody<F>
where
    Ctx: WorkerCtx,
    R: Send + 'static,
    F: Send + 'static,
    F: for<'a> FnOnce(
        &'a Instance,
        &'a mut Store<Ctx>,
    )
        -> Pin<Box<dyn Future<Output = Result<R, WorkerExecutorError>> + Send + 'a>>,
{
    fn invoke<'a>(
        self,
        instance: &'a Instance,
        store: &'a mut Store<Ctx>,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        super::entity_invocation::EntityBodyOutcome<R>,
                        WorkerExecutorError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            (self.1)(instance, store)
                .await
                .map(super::entity_invocation::EntityBodyOutcome::Completed)
        })
    }

    fn call_identity(&self) -> EntityCallIdentity {
        EntityCallIdentity::new(self.0.clone())
    }
}

impl<Ctx: WorkerCtx> HostedInstance<Ctx> {
    pub(crate) fn set_entity_body_finalization(
        &mut self,
        finalization: super::entity_invocation::EntityBodyFinalization,
    ) {
        self.store
            .data_mut()
            .durable_ctx_mut()
            .entity_body_finalization = finalization;
    }

    pub(crate) fn into_cleanup_context(self) -> ObservedPrimaryStore<Ctx> {
        self.store
            .data()
            .durable_ctx()
            .tool_trap_disposal
            .store(true, Ordering::Release);
        self.store.into_data()
    }

    pub(crate) fn into_returned_context(self) -> ObservedPrimaryStore<Ctx> {
        self.store
            .data()
            .durable_ctx()
            .begin_stream_runtime_teardown();
        self.store.into_data()
    }

    pub(crate) fn into_parts(self) -> (Instance, ObservedPrimaryStore<Store<Ctx>>) {
        (self.instance, self.store.into_inner())
    }

    pub(crate) async fn prepare_tool_parent_end(&mut self) -> Result<(), WorkerExecutorError> {
        let errors =
            crate::durable_host::tool::prepare_tool_parent_end(&mut self.store.as_context_mut())
                .await;
        self.classify_finalization_errors(errors).await
    }

    async fn classify_finalization_errors(
        &mut self,
        errors: Vec<anyhow::Error>,
    ) -> Result<(), WorkerExecutorError> {
        crate::durable_host::tool::durability::native_finalization_failures(
            self.store.data().durable_ctx(),
            errors,
        )
        .await
    }

    pub(crate) async fn settle_tool_children(
        mut self,
        parent: crate::worker::owner_lane::OwnerInvocationId,
    ) -> Result<(), WorkerExecutorError> {
        let errors = crate::durable_host::tool::settle_tool_children(
            &mut self.store.as_context_mut(),
            parent,
        )
        .await;
        let result = self.classify_finalization_errors(errors).await;
        // A trapped Store is disposed of, not driven to normal guest EXIT.
        drop(self);
        result
    }

    pub(crate) fn filesystem_invocation(
        &self,
    ) -> Option<crate::services::agent_filesystem::FilesystemInvocation> {
        self.store
            .data()
            .durable_ctx()
            .filesystem_generation_handle()
            .invocation()
    }

    /// Runs one entity export with an installed invocation scope and then destroys its Store.
    /// The owned task keeps an already-launched invocation running when its caller is cancelled;
    /// every completion path settles fuel and drops the transient Store.
    pub async fn invoke_scoped<R, F>(
        self,
        scope: EntityInvocationScope,
        caller: Caller,
        invoke: F,
    ) -> Result<R, WorkerExecutorError>
    where
        R: Send + 'static,
        F: Send + 'static,
        F: for<'a> FnOnce(
            &'a Instance,
            &'a mut Store<Ctx>,
        ) -> Pin<
            Box<dyn Future<Output = Result<R, WorkerExecutorError>> + Send + 'a>,
        >,
    {
        tokio::spawn(async move {
            let cancellation = tokio_util::sync::CancellationToken::new();
            let registration = self
                .slot
                .as_ref()
                .ok_or_else(|| WorkerExecutorError::runtime("Entity instance has no slot"))?
                .register(&scope, cancellation.clone())?;
            tokio::select! {
                result = self.invoke_scoped_inner(
                    scope,
                    &registration,
                    ClosureEntityInvocationBody(caller, invoke),
                ) => result?.completed(),
                _ = cancellation.cancelled() => {
                    Err(WorkerExecutorError::runtime("Entity body was cancelled"))
                }
            }
        })
        .await
        .map_err(|error| {
            WorkerExecutorError::runtime(if error.is_panic() {
                "Entity invocation task panicked".to_string()
            } else {
                format!("Entity invocation task was cancelled: {error}")
            })
        })?
    }

    pub(crate) async fn invoke_scoped_registered_retained<R, F>(
        mut self,
        scope: EntityInvocationScope,
        registration: &EntitySlotRegistration,
        invoke: F,
    ) -> (
        Result<super::entity_invocation::EntityBodyOutcome<R>, WorkerExecutorError>,
        Self,
    )
    where
        R: Send + 'static,
        F: EntityInvocationBody<Ctx, R>,
    {
        let result = self
            .invoke_scoped_inner_retained(scope, registration, invoke)
            .await;
        (result, self)
    }

    async fn invoke_scoped_inner<R, F>(
        mut self,
        scope: EntityInvocationScope,
        registration: &EntitySlotRegistration,
        invoke: F,
    ) -> Result<super::entity_invocation::EntityBodyOutcome<R>, WorkerExecutorError>
    where
        R: Send + 'static,
        F: EntityInvocationBody<Ctx, R>,
    {
        self.invoke_scoped_inner_retained(scope, registration, invoke)
            .await
    }

    async fn invoke_scoped_inner_retained<R, F>(
        &mut self,
        scope: EntityInvocationScope,
        registration: &EntitySlotRegistration,
        invoke: F,
    ) -> Result<super::entity_invocation::EntityBodyOutcome<R>, WorkerExecutorError>
    where
        R: Send + 'static,
        F: EntityInvocationBody<Ctx, R>,
    {
        let OwnerRuntime::Entity(entity) = &self.runtime else {
            return Err(WorkerExecutorError::runtime(
                "invoke_scoped can only be used with an entity instance",
            ));
        };
        if scope.owner_id() != &self.owner_id
            || scope.invocation_id().entity() != entity
            || scope.activation().executable_opt() != Some(&self.executable)
            || scope.activation().filesystem() != self.filesystem
        {
            return Err(WorkerExecutorError::runtime(
                "Entity invocation scope does not match its instance host",
            ));
        }

        registration
            .attach_linear_memory(self.store.data().durable_ctx().linear_memory_tracker())?;
        let execution_mode = scope.mode();
        let body_hook = self.store.data().entity_invocation_body_hook();

        match self.store.data().entity_invocation_scope() {
            Some(installed) if installed != &scope => {
                return Err(WorkerExecutorError::runtime(
                    "Entity invocation scope does not match the scope installed during instantiation",
                ));
            }
            Some(_) => {}
            None => self
                .store
                .data_mut()
                .set_entity_invocation_scope(Some((scope, invoke.call_identity())))?,
        }
        let _usage = self.store.data().durable_ctx().begin_guest_resource_usage();
        self.store
            .data()
            .durable_ctx()
            .activate_live_resource_usage();
        if let Some(hook) = body_hook.as_ref() {
            hook.before_invocation(execution_mode).await;
        }
        let mut result =
            std::panic::AssertUnwindSafe(invoke.invoke(&self.instance, &mut self.store))
                .catch_unwind()
                .await;
        if result.is_ok()
            && let Some(hook) = body_hook.as_ref()
        {
            hook.before_completion(execution_mode).await;
        }
        if execution_mode == InvocationExecutionMode::ReplayingCompleted
            && let Ok(Ok(super::entity_invocation::EntityBodyOutcome::Completed(response))) =
                &mut result
            && let Some(response) = (response as &mut dyn std::any::Any)
                .downcast_mut::<golem_common::model::oplog::HostResponseEntityInvocation>(
            )
            && let Some(hook) = body_hook
        {
            hook.mutate_completed_reconstruction_response(response);
        }
        // A returned export cannot re-enter the Store, even when later materialization
        // fails. Keep its scope through original-context cleanup after Store destruction.
        let retained_cleanup = self
            .store
            .data()
            .durable_ctx()
            .entity_body_finalization
            .guest_returned()
            || matches!(
                &result,
                Ok(Ok(super::entity_invocation::EntityBodyOutcome::Cancelled
                    | super::entity_invocation::EntityBodyOutcome::Completed(
                        _
                    )))
            );
        let cleanup = if retained_cleanup {
            Ok(())
        } else {
            self.finish_scoped_invocation()
        };

        match result {
            Ok(result) => {
                cleanup?;
                result
            }
            Err(payload) => {
                let _ = cleanup;
                let details = payload
                    .downcast_ref::<&str>()
                    .map(|message| (*message).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic payload".to_string());
                Err(WorkerExecutorError::runtime(format!(
                    "Entity invocation body panicked: {details}"
                )))
            }
        }
    }

    fn finish_scoped_invocation(&mut self) -> Result<(), WorkerExecutorError> {
        self.store.data_mut().set_entity_invocation_scope(None)
    }
}

#[cfg(test)]
mod monthly_tests;

#[cfg(test)]
mod tests {
    use super::{
        FailureProvenance, ObservedPrimaryStore, PrimaryStore, StoreFuelGuard,
        instantiation_failure, interrupt_kind_in, resource_capacity_trap,
    };
    use crate::metrics::resource_release::{Cause, tests::TestMetrics};
    use crate::workerctx::FuelManagement;
    use futures::FutureExt;
    use golem_common::model::oplog::AgentError;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use test_r::{test, timeout};
    use wasmtime::component::{Component, Linker};
    use wasmtime::{AsContextMut, Config, Engine};

    #[test]
    fn epoch_capacity_trap_preserves_unavailability_and_retry_classification() {
        use crate::model::TrapType;
        use crate::workerctx::default::Context;
        use golem_common::model::agent::AgentMode;
        use golem_common::model::oplog::OplogIndex;

        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let unavailable = AgentError::Unknown(
                crate::services::resource_limits::MonthlyResourceCapacityError::UNAVAILABLE_REASON
                    .to_string(),
            );
            let trap = TrapType::from_error::<Context>(
                &resource_capacity_trap(mode, unavailable.clone()).into(),
                OplogIndex::INITIAL,
                mode,
            );
            assert!(matches!(&trap, TrapType::Error { error, .. } if *error == unavailable));
            assert_eq!(
                crate::durable_host::DurableWorkerCtx::<Context>::fixed_decision_for_trap_type(
                    &trap
                ),
                None,
                "infrastructure failures must retain the existing policy retry path"
            );
        }
    }

    #[test]
    fn epoch_capacity_trap_retains_raw_suspend_only_for_resource_exhaustion() {
        use golem_common::model::InterruptKind;
        use golem_common::model::agent::AgentMode;
        use golem_common::model::oplog::{
            EphemeralCannotSuspendError, EphemeralFuelExhaustedError,
        };
        use golem_service_base::error::worker_executor::WorkerExecutorError;

        for exhaustion in [
            AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError {
                reason: "monthly memory exhausted".to_string(),
            }),
            AgentError::EphemeralFuelExhausted(EphemeralFuelExhaustedError { overdraft_limit: 0 }),
        ] {
            let durable = resource_capacity_trap(AgentMode::Durable, exhaustion.clone());
            assert!(matches!(
                durable.root_cause().downcast_ref::<InterruptKind>(),
                Some(InterruptKind::Suspend(_))
            ));
            let ephemeral = resource_capacity_trap(AgentMode::Ephemeral, exhaustion.clone());
            assert!(matches!(
                ephemeral.root_cause().downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::InvocationFailed { error, .. }) if *error == exhaustion
            ));
        }
    }

    /// A durable host call that the core `start` function performs (for example `getenv` in a
    /// Rust component's `_initialize`) fails with `WorkerExecutorError::Interrupted` when the
    /// worker is interrupted during replay. Instantiation must report that as an interruption,
    /// not as a creation failure, so the worker is suspended instead of marked as failed.
    /// An ephemeral agent error passes through only for the primary Store, and an unavailable
    /// monthly policy stays a creation failure, so the start retries it.
    #[test]
    #[timeout("10s")]
    async fn instantiation_error_classification_recognises_host_call_interruption()
    -> anyhow::Result<()> {
        use golem_common::model::InterruptKind;
        use golem_common::model::Timestamp;
        use golem_common::model::entity::{AgentEntity, OwnerRuntime};
        use golem_common::model::oplog::EphemeralCannotSuspendError;
        use golem_common::model::tool::ToolName;
        use golem_service_base::error::worker_executor::WorkerExecutorError;

        let engine =
            Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())?;
        let component = Component::new(
            &engine,
            r#"(component
                (import "host-call" (func $host_call))
                (core func $host_call (canon lower (func $host_call)))
                (core module $m
                    (import "" "host-call" (func $host_call))
                    (func $init (call $host_call))
                    (start $init))
                (core instance (instantiate $m
                    (with "" (instance (export "host-call" (func $host_call)))))))"#,
        )?;

        let suspended_at = Timestamp::now_utc();
        let interrupted = WorkerExecutorError::Interrupted {
            kind: InterruptKind::Suspend(suspended_at),
        };
        let cannot_suspend = WorkerExecutorError::InvocationFailed {
            error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError {
                reason: "monthly memory exhausted".to_string(),
            }),
            stderr: String::new(),
        };
        let unavailable = WorkerExecutorError::InvocationFailed {
            error: AgentError::Unknown(
                crate::services::resource_limits::MonthlyResourceCapacityError::UNAVAILABLE_REASON
                    .to_string(),
            ),
            stderr: String::new(),
        };
        let entity = OwnerRuntime::Entity(AgentEntity::Tool(ToolName::try_from("lookup").unwrap()));
        for (failure, expected, for_agent, for_entity) in [
            (
                interrupted.clone(),
                Some(InterruptKind::Suspend(suspended_at)),
                Some(interrupted.clone()),
                Some(interrupted),
            ),
            (cannot_suspend.clone(), None, Some(cannot_suspend), None),
            (unavailable, None, None, None),
            (
                WorkerExecutorError::runtime("registry unavailable"),
                None,
                None,
                None,
            ),
        ] {
            let mut linker = Linker::<()>::new(&engine);
            let host_failure = failure.clone();
            linker
                .root()
                .func_wrap("host-call", move |_, (): ()| -> wasmtime::Result<()> {
                    Err(host_failure.clone())?
                })?;
            let mut store = wasmtime::Store::new(&engine, ());
            store.set_fuel(u64::MAX)?;
            store.set_epoch_deadline(1);
            let error = linker
                .instantiate_pre(&component)?
                .instantiate_async(&mut store)
                .await
                .unwrap_err();

            assert!(
                error.downcast_ref::<wasmtime::WasmBacktrace>().is_some(),
                "the reproducer must exercise Wasmtime's attached backtrace context"
            );
            assert_eq!(interrupt_kind_in(&error), expected, "{failure}");
            assert_eq!(
                instantiation_failure(&OwnerRuntime::Agent, &error),
                for_agent,
                "{failure}"
            );
            assert_eq!(
                instantiation_failure(&entity, &error),
                for_entity,
                "{failure}"
            );
            let provenance = match failure {
                WorkerExecutorError::Interrupted { .. } => FailureProvenance::Lifecycle,
                _ => FailureProvenance::Host,
            };
            assert_eq!(
                crate::worker::invocation::failure_provenance(&error),
                provenance,
                "{failure}"
            );
        }
        Ok(())
    }

    /// A Wasm instruction trap in the start function of the core initializer is a failure of the
    /// target code, with a Wasm backtrace or without.
    #[test]
    #[timeout("10s")]
    async fn an_unreachable_start_function_is_a_target_instruction_failure() -> anyhow::Result<()> {
        let engine =
            Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())?;
        let component = Component::new(
            &engine,
            r#"(component
                (core module $m
                    (func $init unreachable)
                    (start $init))
                (core instance (instantiate $m)))"#,
        )?;
        let linker = Linker::<()>::new(&engine);
        let mut store = wasmtime::Store::new(&engine, ());
        store.set_fuel(u64::MAX)?;
        store.set_epoch_deadline(1);
        let error = linker
            .instantiate_pre(&component)?
            .instantiate_async(&mut store)
            .await
            .unwrap_err();

        assert_eq!(
            crate::worker::invocation::failure_provenance(&error),
            FailureProvenance::TargetInstruction,
            "{error:#}"
        );
        assert_eq!(
            instantiation_failure(&golem_common::model::entity::OwnerRuntime::Agent, &error),
            None
        );
        Ok(())
    }

    struct FuelTestContext {
        borrowed: bool,
        returned_at: Arc<AtomicU64>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for FuelTestContext {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    impl FuelManagement for FuelTestContext {
        fn observe_fuel_execution(&mut self, _current_level: u64, _entering_wasm: bool) -> bool {
            false
        }
        fn fuel_metering_enabled(&self) -> bool {
            true
        }

        fn ensure_fuel(&mut self, _current_level: u64) -> Result<(), AgentError> {
            self.borrowed = true;
            Ok(())
        }

        fn return_fuel(&mut self, current_level: u64) -> u64 {
            self.settle_fuel(current_level);
            0
        }

        fn settle_fuel(&mut self, current_level: u64) {
            assert!(self.borrowed);
            self.returned_at.store(current_level, Ordering::Release);
        }
    }

    #[test]
    fn dropping_guard_settles_fuel_borrowed_before_invocation() -> anyhow::Result<()> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config)?;
        let returned_at = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let mut store = ObservedPrimaryStore::new(
            &engine,
            FuelTestContext {
                borrowed: false,
                returned_at: returned_at.clone(),
                dropped: dropped.clone(),
            },
            None,
        );
        store.set_fuel(123)?;
        store
            .data_mut()
            .ensure_fuel(123)
            .expect("test fuel borrow must succeed");

        drop(StoreFuelGuard::new(store));

        assert_eq!(returned_at.load(Ordering::Acquire), 123);
        assert!(dropped.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn primary_disposal_retains_context_after_releasing_the_physical_runtime() -> anyhow::Result<()>
    {
        let engine =
            Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())?;
        let returned_at = Arc::new(AtomicU64::new(u64::MAX));
        let dropped = Arc::new(AtomicBool::new(false));
        let runtime = super::super::suspension::RuntimeStore::new(
            super::super::suspension::OwnerSuspension::new(),
        );
        let observer = Arc::downgrade(&runtime);
        let mut store = wasmtime::Store::new(
            &engine,
            FuelTestContext {
                borrowed: true,
                returned_at: returned_at.clone(),
                dropped: dropped.clone(),
            },
        );
        store.as_context_mut().set_runtime_observer(runtime)?;
        store.set_fuel(137)?;
        let mut store = PrimaryStore::new(store);
        store.dispose();
        assert!(observer.upgrade().is_none());
        assert!(!dropped.load(Ordering::Acquire));
        assert!(Arc::ptr_eq(&store.data().returned_at, &returned_at));
        assert_eq!(returned_at.load(Ordering::Acquire), 137);
        store.data_mut().borrowed = false;
        store.dispose();
        drop(store);
        assert!(dropped.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    #[timeout("10s")]
    async fn trapped_store_into_data_retains_original_context_after_runtime_disposal()
    -> anyhow::Result<()> {
        let engine =
            Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())?;
        let component = Component::new(
            &engine,
            r#"(component
                (core module $m (func $init unreachable) (start $init))
                (core instance (instantiate $m)))"#,
        )?;
        let returned_at = Arc::new(AtomicU64::new(u64::MAX));
        let dropped = Arc::new(AtomicBool::new(false));
        let runtime = super::super::suspension::RuntimeStore::new(
            super::super::suspension::OwnerSuspension::new(),
        );
        let observer = Arc::downgrade(&runtime);
        let mut store = StoreFuelGuard::new(ObservedPrimaryStore::new(
            &engine,
            FuelTestContext {
                borrowed: true,
                returned_at: returned_at.clone(),
                dropped: dropped.clone(),
            },
            None,
        ));
        store.as_context_mut().set_runtime_observer(runtime)?;
        store.set_fuel(123)?;
        store.set_epoch_deadline(1);
        let error = Linker::new(&engine)
            .instantiate_pre(&component)?
            .instantiate_async(&mut *store)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<wasmtime::Trap>(),
            Some(&wasmtime::Trap::UnreachableCodeReached)
        );
        let remaining = store.get_fuel()?;
        let mut context = store.into_data();
        assert!(
            observer.upgrade().is_none(),
            "the runtime must already be destroyed"
        );
        assert!(!dropped.load(Ordering::Acquire));
        assert!(Arc::ptr_eq(&context.returned_at, &returned_at));
        assert_eq!(returned_at.load(Ordering::Acquire), remaining);
        context.borrowed = false;
        drop(context);
        assert!(dropped.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    #[timeout("10s")]
    async fn primary_store_release_observes_core_initialization_trap() -> anyhow::Result<()> {
        let engine =
            Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())?;
        let component = Component::new(
            &engine,
            r#"(component
                (core module $m (func $init unreachable) (start $init))
                (core instance (instantiate $m)))"#,
        )?;
        let metrics = TestMetrics::new();
        let scope = metrics.scope();
        let driver = scope.accepted_driver();
        scope.freeze_cause(Cause::Interrupt);
        let returned_at = Arc::new(AtomicU64::new(u64::MAX));
        let dropped = Arc::new(AtomicBool::new(false));
        let runtime = super::super::suspension::RuntimeStore::new(
            super::super::suspension::OwnerSuspension::new(),
        );
        let observer = Arc::downgrade(&runtime);
        let result = async {
            let mut store = StoreFuelGuard::new(ObservedPrimaryStore::new(
                &engine,
                FuelTestContext {
                    borrowed: true,
                    returned_at: returned_at.clone(),
                    dropped: dropped.clone(),
                },
                Some(&scope),
            ));
            store.as_context_mut().set_runtime_observer(runtime)?;
            store.set_fuel(123)?;
            store.set_epoch_deadline(1);
            scope.seal();
            assert_eq!(metrics.pending("accepted_stop", "primary_store_drop"), 1.0);
            metrics.advance(2000);
            Linker::new(&engine)
                .instantiate_pre(&component)?
                .instantiate_async(&mut *store)
                .await
        }
        .await;
        assert_eq!(
            result.unwrap_err().downcast_ref::<wasmtime::Trap>(),
            Some(&wasmtime::Trap::UnreachableCodeReached)
        );
        assert!(observer.upgrade().is_none());
        assert!(dropped.load(Ordering::Acquire));
        assert_ne!(returned_at.load(Ordering::Acquire), u64::MAX);
        assert_eq!(
            metrics.count("accepted_stop", "primary_execution_stopped", "released"),
            1.0
        );
        assert_eq!(
            metrics.count("accepted_stop", "primary_store_drop", "released"),
            1.0
        );
        assert_eq!(
            metrics.count("accepted_stop", "end_to_end", "released"),
            0.0
        );
        driver.complete();
        metrics.assert_finished("accepted_stop", "released");
        Ok(())
    }

    #[test]
    #[timeout("10s")]
    async fn primary_store_release_observes_cancelled_core_initialization() -> anyhow::Result<()> {
        let engine =
            Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())?;
        let component = Component::new(
            &engine,
            r#"(component
                (core module $m (func $init (loop br 0)) (start $init))
                (core instance (instantiate $m)))"#,
        )?;
        let metrics = TestMetrics::new();
        let scope = metrics.scope();
        let returned_at = Arc::new(AtomicU64::new(u64::MAX));
        let dropped = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let entered_callback = entered.clone();
        let runtime = super::super::suspension::RuntimeStore::new(
            super::super::suspension::OwnerSuspension::new(),
        );
        let observer = Arc::downgrade(&runtime);
        let mut initializing = Box::pin(async {
            let mut store = StoreFuelGuard::new(ObservedPrimaryStore::new(
                &engine,
                FuelTestContext {
                    borrowed: true,
                    returned_at: returned_at.clone(),
                    dropped: dropped.clone(),
                },
                Some(&scope),
            ));
            store.as_context_mut().set_runtime_observer(runtime)?;
            store.set_fuel(123)?;
            store.set_epoch_deadline(0);
            store.epoch_deadline_callback(move |_| {
                entered_callback.store(true, Ordering::Release);
                Ok(wasmtime::UpdateDeadline::YieldCustom(
                    1,
                    futures::future::pending().boxed(),
                ))
            });
            Linker::new(&engine)
                .instantiate_pre(&component)?
                .instantiate_async(&mut *store)
                .await
        });
        assert!(futures::poll!(initializing.as_mut()).is_pending());
        assert!(entered.load(Ordering::Acquire));
        let driver = scope.accepted_driver();
        scope.freeze_cause(Cause::Interrupt);
        scope.seal();
        assert_eq!(metrics.pending("accepted_stop", "primary_store_drop"), 1.0);
        assert!(!dropped.load(Ordering::Acquire));
        metrics.advance(2000);
        drop(initializing);
        assert!(observer.upgrade().is_none());
        assert!(dropped.load(Ordering::Acquire));
        assert_ne!(returned_at.load(Ordering::Acquire), u64::MAX);
        assert_eq!(
            metrics.count("accepted_stop", "primary_execution_stopped", "released"),
            1.0
        );
        assert_eq!(
            metrics.count("accepted_stop", "primary_store_drop", "released"),
            1.0
        );
        assert_eq!(
            metrics.count("accepted_stop", "end_to_end", "released"),
            0.0
        );
        driver.complete();
        metrics.assert_finished("accepted_stop", "released");
        Ok(())
    }
}
