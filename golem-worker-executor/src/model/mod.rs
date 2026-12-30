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

use crate::worker::filesystem_snapshots::ReplayBaseline;
use crate::workerctx::WorkerCtx;
use futures::future::ready;
use golem_common::model::InterruptKind;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::TypedAgentConfigEntry;
use golem_common::model::agent::{AgentMode, AgentTypeName};
use golem_common::model::card::EffectiveSurface;
use golem_common::model::card::StoredCard;
use golem_common::model::component::ComponentRevision;
use golem_common::model::invocation_context::{
    AttributeValue, InvocationContextSpan, InvocationContextStack, SpanId, TraceId,
};
use golem_common::model::oplog::{
    AgentError, AgentTerminatedByQuotaError, EphemeralCannotSuspendError, ReadOnlyViolationError,
    UpdateDescription,
};
use golem_common::model::regions::DeletedRegions;
use golem_common::model::{
    AgentId, AgentInvocationOutput, OplogIndex, PendingUpdateRef, ShardAssignment, ShardId,
    Timestamp,
};
use golem_service_base::error::worker_executor::{GolemSpecificWasmTrap, WorkerExecutorError};
use golem_service_base::model::component::Component;
use nonempty_collections::NEVec;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Debug, Display, Formatter};
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
use wasmtime::Trap;

pub mod event;
pub mod public_oplog;

pub trait ShardAssignmentCheck {
    fn check_worker(&self, agent_id: &AgentId) -> Result<(), WorkerExecutorError>;
}

impl ShardAssignmentCheck for ShardAssignment {
    fn check_worker(&self, agent_id: &AgentId) -> Result<(), WorkerExecutorError> {
        let shard_id = ShardId::from_agent_id(agent_id, self.number_of_shards);
        if self.contains(&shard_id) {
            Ok(())
        } else {
            Err(WorkerExecutorError::invalid_shard_id(
                shard_id,
                self.shard_id_set(),
            ))
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotSource {
    Automatic,
    ManualUpdate,
    SnapshotAssistedAutomatic,
}

/// What the replay of a start is for. A replay with any purpose but `None` is speculative: a
/// failure of a recorded invocation during it writes no invocation error, and the start decides
/// what the failure means.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotReplayPurpose {
    None,
    /// The replay after a periodic record.
    PeriodicRecovery,
    /// The replay after the record that a pending snapshot-assisted update selected.
    AssistedUpdate,
    /// The replay of the history for a pending automatic update without a selected record, from
    /// the authoritative baseline or from the start.
    AutomaticUpdate,
}

/// The pending update at the head of the queue of an agent, with its description read from its
/// `PendingUpdate` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HydratedUpdate {
    /// The queue element, which pairs the update with its admission.
    pub reference: PendingUpdateRef,
    /// The description of the `PendingUpdate` entry at `reference.oplog_index`.
    pub description: UpdateDescription,
}

/// Worker-specific configuration. These values are used to initialize the worker, and they can
/// be different for each worker.
#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub skipped_regions: DeletedRegions,
    pub total_linear_memory_size: u64,
    pub component_revision_for_replay: ComponentRevision,
    pub created_by: AccountId,
    pub created_by_email: AccountEmail,
    pub initial_agent_config: Vec<TypedAgentConfigEntry>,
    /// The replay inputs of the baseline of the start.
    pub(crate) replay: ReplayBaseline,
    pub agent_effective_surface: EffectiveSurface,
    pub authority_wallet: Option<Vec<StoredCard>>,
    pub(crate) entity_start_index: Option<OplogIndex>,
    pub owner_component_metadata: Option<Arc<Component>>,
}

impl AgentConfig {
    pub(crate) fn new(
        skipped_regions: DeletedRegions,
        total_linear_memory_size: u64,
        component_revision_for_replay: ComponentRevision,
        created_by: AccountId,
        created_by_email: AccountEmail,
        initial_agent_config: Vec<TypedAgentConfigEntry>,
        replay: ReplayBaseline,
        agent_effective_surface: EffectiveSurface,
        authority_wallet: Option<Vec<StoredCard>>,
        entity_start_index: Option<OplogIndex>,
        owner_component_metadata: Option<Arc<Component>>,
    ) -> AgentConfig {
        AgentConfig {
            skipped_regions,
            total_linear_memory_size,
            component_revision_for_replay,
            created_by,
            created_by_email,
            initial_agent_config,
            replay,
            agent_effective_surface,
            authority_wallet,
            entity_start_index,
            owner_component_metadata,
        }
    }

    /// Strips the variables that Golem sets, so neither a create override nor an environment
    /// that a fork copies can set them.
    pub(crate) fn remove_dynamic_vars(worker_env: &mut Vec<(String, String)>) {
        worker_env.retain(|(key, _)| {
            key != "GOLEM_AGENT_ID"
                && key != "GOLEM_AGENT_KEY"
                && key != "GOLEM_AGENT_TYPE"
                && key != "GOLEM_COMPONENT_REVISION"
        });
    }

    /// `agent_key` is the canonical key of a keyed agent. Other agents have no
    /// `GOLEM_AGENT_KEY`.
    pub(crate) fn enrich_env(
        worker_env: &mut Vec<(String, String)>,
        agent_id: &AgentId,
        agent_key: Option<&str>,
        agent_type: &Option<AgentTypeName>,
        target_component_revision: Option<ComponentRevision>,
    ) {
        Self::remove_dynamic_vars(worker_env);
        worker_env.push((String::from("GOLEM_AGENT_ID"), agent_id.to_string()));
        if let Some(agent_key) = agent_key {
            worker_env.push((String::from("GOLEM_AGENT_KEY"), agent_key.to_string()));
        }
        if let Some(revision) = target_component_revision {
            worker_env.push((
                String::from("GOLEM_COMPONENT_REVISION"),
                revision.to_string(),
            ));
        }
        if let Some(agent_type) = agent_type {
            worker_env.push((String::from("GOLEM_AGENT_TYPE"), agent_type.to_string()));
        }
    }

    /// Applies an invocation's env overlay over its environment: an overlay value replaces the
    /// value of the same name. An overlay never sets a name that Golem reserves: any `GOLEM_*`
    /// name, and `TMPDIR`, `TOOL_TMP` and `TOOL_CONFIG`, which Golem reserves for the per-tool
    /// roots of a tool invocation.
    pub(crate) fn apply_env_overlay(
        worker_env: &mut Vec<(String, String)>,
        overlay: &golem_common::model::entity::EnvOverlay,
    ) {
        let applied = overlay
            .iter()
            .filter(|(name, _)| {
                !name.starts_with("GOLEM_")
                    && !matches!(name.as_str(), "TMPDIR" | "TOOL_TMP" | "TOOL_CONFIG")
            })
            .collect::<Vec<_>>();
        worker_env.retain(|(name, _)| !applied.iter().any(|(applied, _)| *applied == name));
        worker_env.extend(
            applied
                .into_iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
    }
}

/// Information about the available resources for the worker.
#[derive(Debug, Clone)]
pub struct CurrentResourceLimits {
    /// The available fuel to borrow
    pub fuel: u64,
    /// The maximum amount of memory that can be used by the worker
    pub max_memory: usize,
}

#[derive(Clone, Debug)]
pub enum ExecutionStatus {
    Loading {
        agent_mode: AgentMode,
        timestamp: Timestamp,
        interrupt_signal: Arc<tokio::sync::broadcast::Sender<InterruptKind>>,
    },
    Running {
        agent_mode: AgentMode,
        timestamp: Timestamp,
        interrupt_signal: Arc<tokio::sync::broadcast::Sender<InterruptKind>>,
    },
    Suspended {
        agent_mode: AgentMode,
        timestamp: Timestamp,
    },
    Interrupting {
        interrupt_kind: InterruptKind,
        await_interruption: Arc<tokio::sync::broadcast::Sender<()>>,
        agent_mode: AgentMode,
        timestamp: Timestamp,
    },
}

impl ExecutionStatus {
    /// Marks the agent as running an invocation. A loading agent keeps its interrupt signal, a
    /// suspended one gets a new signal, and a running or interrupting one stays as it is.
    pub fn start_running(&mut self) {
        match self {
            Self::Running { .. } | Self::Interrupting { .. } => {}
            Self::Suspended { agent_mode, .. } => {
                *self = Self::Running {
                    agent_mode: *agent_mode,
                    timestamp: Timestamp::now_utc(),
                    interrupt_signal: Arc::new(tokio::sync::broadcast::channel(128).0),
                };
            }
            Self::Loading {
                agent_mode,
                interrupt_signal,
                ..
            } => {
                *self = Self::Running {
                    agent_mode: *agent_mode,
                    timestamp: Timestamp::now_utc(),
                    interrupt_signal: interrupt_signal.clone(),
                };
            }
        }
    }

    pub(crate) fn loading(agent_mode: AgentMode) -> Self {
        Self::Loading {
            agent_mode,
            timestamp: Timestamp::now_utc(),
            interrupt_signal: Arc::new(tokio::sync::broadcast::channel(128).0),
        }
    }

    pub(crate) fn publish_interrupt(
        &mut self,
        kind: InterruptKind,
        receipt: Arc<tokio::sync::broadcast::Sender<()>>,
        signal: Option<&Arc<tokio::sync::broadcast::Sender<InterruptKind>>>,
    ) -> bool {
        if let Self::Interrupting { interrupt_kind, .. } = self {
            if matches!(*interrupt_kind, InterruptKind::Restart)
                && !matches!(kind, InterruptKind::Restart)
            {
                *interrupt_kind = kind;
            }
            return true;
        }
        if let Some(signal) = signal {
            let _ = signal.send(kind);
        }
        match self {
            Self::Loading { .. } | Self::Running { .. } => {
                *self = Self::Interrupting {
                    interrupt_kind: kind,
                    await_interruption: receipt,
                    agent_mode: self.agent_mode(),
                    timestamp: Timestamp::now_utc(),
                };
                true
            }
            Self::Suspended { .. } => false,
            Self::Interrupting { .. } => unreachable!(),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, ExecutionStatus::Running { .. })
    }

    pub fn timestamp(&self) -> Timestamp {
        match self {
            ExecutionStatus::Loading { timestamp, .. } => *timestamp,
            ExecutionStatus::Running { timestamp, .. } => *timestamp,
            ExecutionStatus::Suspended { timestamp, .. } => *timestamp,
            ExecutionStatus::Interrupting { timestamp, .. } => *timestamp,
        }
    }

    pub fn agent_mode(&self) -> AgentMode {
        match self {
            ExecutionStatus::Loading {
                agent_mode: component_type,
                ..
            } => *component_type,
            ExecutionStatus::Running {
                agent_mode: component_type,
                ..
            } => *component_type,
            ExecutionStatus::Suspended {
                agent_mode: component_type,
                ..
            } => *component_type,
            ExecutionStatus::Interrupting {
                agent_mode: component_type,
                ..
            } => *component_type,
        }
    }

    pub fn set_agent_mode(&mut self, new_agent_mode: AgentMode) {
        match self {
            ExecutionStatus::Loading {
                agent_mode: component_type,
                ..
            } => *component_type = new_agent_mode,
            ExecutionStatus::Running {
                agent_mode: component_type,
                ..
            } => *component_type = new_agent_mode,
            ExecutionStatus::Suspended {
                agent_mode: component_type,
                ..
            } => *component_type = new_agent_mode,
            ExecutionStatus::Interrupting {
                agent_mode: component_type,
                ..
            } => *component_type = new_agent_mode,
        }
    }

    pub fn create_await_interrupt_signal(
        &self,
    ) -> Pin<Box<dyn Future<Output = InterruptKind> + Send>> {
        match self {
            ExecutionStatus::Loading {
                interrupt_signal, ..
            }
            | ExecutionStatus::Running {
                interrupt_signal, ..
            } => {
                let mut rx = interrupt_signal.subscribe();
                Box::pin(async move {
                    rx.recv()
                        .await
                        .unwrap_or(InterruptKind::Interrupt(Timestamp::now_utc()))
                })
            }
            ExecutionStatus::Suspended { .. } => Box::pin(pending()),
            ExecutionStatus::Interrupting { interrupt_kind, .. } => {
                Box::pin(ready(*interrupt_kind))
            }
        }
    }
}

/// Where a failure of guest code came from, decided while the Wasmtime error chain still
/// exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureProvenance {
    /// A Wasm instruction trap of the guest, such as a panic.
    TargetInstruction,
    /// The guest returned an agent error.
    TargetReturned,
    /// The host failed: a host error, an executor error, a resource limit or a deadline.
    Host,
    /// The execution was interrupted or exited.
    Lifecycle,
}

/// Describes the various reasons a worker can run into a trap
#[derive(Clone, Debug)]
pub enum TrapType {
    /// Interrupted through Golem (including user interrupts, suspends, jumps, etc.)
    Interrupt(InterruptKind),
    /// Called the WASI exit function
    Exit,
    /// Failed with an error
    Error {
        error: AgentError,
        retry_from: OplogIndex,
        /// Ephemeral semantic-retry override carried from the host call that
        /// produced this trap. Populated when `try_trigger_retry` resolved a
        /// named retry policy with full host-call properties (e.g. HTTP
        /// `status-code`) before escalating to trap+replay. Consumed once by
        /// `get_recovery_decision_on_trap_with_semantic` so the post-trap
        /// recovery decision uses the same verdict the inline path would have.
        ///
        /// Always `None` for guest-originated traps and for non-host failures.
        semantic_trap_retry_override:
            Option<crate::durable_host::durability::SemanticTrapRetryOverride>,
        /// Where the failure came from.
        provenance: FailureProvenance,
    },
}

pub(crate) fn deterministic_guest_trap(root_cause: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        root_cause.downcast_ref::<Trap>(),
        Some(
            Trap::StackOverflow
                | Trap::UnreachableCodeReached
                | Trap::MemoryOutOfBounds
                | Trap::TableOutOfBounds
                | Trap::IndirectCallToNull
                | Trap::BadSignature
                | Trap::IntegerOverflow
                | Trap::IntegerDivisionByZero
                | Trap::BadConversionToInteger
                | Trap::HeapMisaligned
                | Trap::NullReference
                | Trap::AtomicWaitNonSharedMemory
                | Trap::UncaughtException
                | Trap::CastFailure
                | Trap::ArrayOutOfBounds
                | Trap::AllocationTooLarge
        )
    ) || root_cause.is::<wasmtime::ThrownException>()
}

impl TrapType {
    pub fn from_worker_executor_error<Ctx: WorkerCtx>(
        error: WorkerExecutorError,
        fallback_retry_from: OplogIndex,
        agent_mode: AgentMode,
    ) -> TrapType {
        match error {
            WorkerExecutorError::PermissionDenied { details } => TrapType::Error {
                error: AgentError::PermissionDenied(details),
                retry_from: fallback_retry_from,
                semantic_trap_retry_override: None,
                provenance: FailureProvenance::Host,
            },
            WorkerExecutorError::ReentrantCall { details } => TrapType::Error {
                error: AgentError::ReentrantCall(details),
                retry_from: fallback_retry_from,
                semantic_trap_retry_override: None,
                provenance: FailureProvenance::Host,
            },
            error => {
                Self::from_error::<Ctx>(&anyhow::Error::new(error), fallback_retry_from, agent_mode)
            }
        }
    }

    /// Classifies an escaping error into a [`TrapType`].
    ///
    /// `fallback_retry_from` supplies the retry point for traps without call-owned context.
    /// When a durable call abandoned for the trap, its own
    /// `DurableCallTrapContext` marker (and, for a resolved named policy, its
    /// `SemanticTrapRetryOverride`) overrides these so the failure is grouped and classified
    /// against the *call's* scope, immune to overlapping siblings.
    pub fn from_error<Ctx: WorkerCtx>(
        error: &anyhow::Error,
        fallback_retry_from: OplogIndex,
        agent_mode: AgentMode,
    ) -> TrapType {
        use crate::durable_host::durability::{
            ClassifiedHostError, HostFailureKind, find_durable_call_trap_context,
            find_semantic_trap_retry_override,
        };

        // Extract any call-owned context carried in the error chain once and reuse it in every
        // `TrapType::Error` construction below. A semantic override (resolved named policy) wins for
        // the retry point; the durable-call context supplies the call-owned retry point (when there
        // is no semantic override).
        let semantic_trap_retry_override = find_semantic_trap_retry_override(error);
        let durable_call_trap_context = find_durable_call_trap_context(error);
        let retry_from = semantic_trap_retry_override
            .as_ref()
            .map(|override_| override_.retry_from)
            .or_else(|| durable_call_trap_context.map(|ctx| ctx.retry_from))
            .unwrap_or(fallback_retry_from);
        // Single constructor for every `TrapType::Error` arm below, so the call-owned/fallback
        // classification is applied uniformly and adding fields stays a one-line change.
        let provenance = crate::worker::invocation::failure_provenance(error);
        let make_error = |error: AgentError| TrapType::Error {
            error,
            retry_from,
            semantic_trap_retry_override: semantic_trap_retry_override.clone(),
            provenance,
        };

        match error.root_cause().downcast_ref::<InterruptKind>() {
            Some(InterruptKind::EntityCancellation) => make_error(AgentError::InternalError(
                "entity cancellation escaped its invocation boundary".to_string(),
            )),
            Some(kind) => TrapType::Interrupt(*kind),
            None => match Ctx::is_exit(error) {
                Some(_) => TrapType::Exit,
                None => match error.root_cause().downcast_ref::<Trap>() {
                    Some(&Trap::StackOverflow) => make_error(AgentError::StackOverflow),
                    _ if deterministic_guest_trap(error.root_cause()) => {
                        make_error(AgentError::DeterministicTrap(format!("{error:#}")))
                    }
                    _ if error.root_cause().is::<wasmtime::GcHeapOutOfMemory<()>>() => {
                        use crate::services::linear_memory::MemoryGrowthFailure;
                        make_error(match error.downcast_ref::<MemoryGrowthFailure>() {
                            Some(MemoryGrowthFailure::ExceededMemoryLimit) => {
                                AgentError::ExceededMemoryLimit
                            }
                            Some(MemoryGrowthFailure::OutOfMemory) | None => {
                                AgentError::OutOfMemory
                            }
                        })
                    }
                    _ => match error.root_cause().downcast_ref::<GolemSpecificWasmTrap>() {
                        Some(GolemSpecificWasmTrap::WorkerOutOfMemory) => {
                            make_error(AgentError::OutOfMemory)
                        }
                        Some(GolemSpecificWasmTrap::WorkerExceededMemoryLimit) => {
                            make_error(AgentError::ExceededMemoryLimit)
                        }
                        Some(GolemSpecificWasmTrap::WorkerExceededTableLimit) => {
                            make_error(AgentError::ExceededTableLimit)
                        }
                        Some(GolemSpecificWasmTrap::WorkerExceededHttpCallLimit) => {
                            make_error(AgentError::ExceededHttpCallLimit)
                        }
                        Some(GolemSpecificWasmTrap::WorkerExceededRpcCallLimit) => {
                            make_error(AgentError::ExceededRpcCallLimit)
                        }
                        Some(GolemSpecificWasmTrap::WorkerMonthlyHttpCallBudgetExhausted) => {
                            match agent_mode {
                                AgentMode::Durable => TrapType::Interrupt(InterruptKind::Suspend(
                                    Timestamp::now_utc(),
                                )),
                                AgentMode::Ephemeral => {
                                    make_error(AgentError::EphemeralCannotSuspend(
                                        EphemeralCannotSuspendError {
                                            reason: "monthly HTTP budget exhausted".to_string(),
                                        },
                                    ))
                                }
                            }
                        }
                        Some(GolemSpecificWasmTrap::WorkerMonthlyRpcCallBudgetExhausted) => {
                            match agent_mode {
                                AgentMode::Durable => TrapType::Interrupt(InterruptKind::Suspend(
                                    Timestamp::now_utc(),
                                )),
                                AgentMode::Ephemeral => {
                                    make_error(AgentError::EphemeralCannotSuspend(
                                        EphemeralCannotSuspendError {
                                            reason: "monthly RPC budget exhausted".to_string(),
                                        },
                                    ))
                                }
                            }
                        }
                        Some(GolemSpecificWasmTrap::AgentTerminatedByQuota {
                            environment_id,
                            resource_name,
                        }) => make_error(AgentError::AgentTerminatedByQuota(
                            AgentTerminatedByQuotaError {
                                environment_id: *environment_id,
                                resource_name: resource_name.clone(),
                            },
                        )),
                        Some(GolemSpecificWasmTrap::AgentThrottledByQuota {
                            timestamp, ..
                        }) => match agent_mode {
                            AgentMode::Durable => {
                                TrapType::Interrupt(InterruptKind::Suspend(*timestamp))
                            }
                            AgentMode::Ephemeral => make_error(AgentError::EphemeralCannotSuspend(
                                EphemeralCannotSuspendError {
                                    reason: "throttled by quota".to_string(),
                                },
                            )),
                        },
                        Some(GolemSpecificWasmTrap::WorkerReadOnlyViolation {
                            method,
                            host_function,
                        }) => make_error(AgentError::ReadOnlyViolation(ReadOnlyViolationError {
                            method: method.clone(),
                            host_function: host_function.clone(),
                        })),
                        None => match error.root_cause().downcast_ref::<WorkerExecutorError>() {
                            Some(WorkerExecutorError::Interrupted {
                                kind: InterruptKind::EntityCancellation,
                            }) => make_error(AgentError::InternalError(
                                "entity cancellation escaped its invocation boundary".to_string(),
                            )),
                            Some(WorkerExecutorError::Interrupted { kind }) => {
                                TrapType::Interrupt(*kind)
                            }
                            // The generic read-only check inside `begin_durable_function` reports
                            // violations as `WorkerExecutorError::ReadOnlyViolation` so the
                            // trap survives `WorkerExecutorError -> wasmtime::Error -> ...`
                            // conversions (which would otherwise discard the original
                            // `GolemSpecificWasmTrap`). We map it back to the same
                            // `AgentError::ReadOnlyViolation` that the per-callsite checks
                            // produce, so SDK consumers see a uniform error.
                            Some(WorkerExecutorError::ReadOnlyViolation {
                                method,
                                host_function,
                            }) => {
                                make_error(AgentError::ReadOnlyViolation(ReadOnlyViolationError {
                                    method: method.clone(),
                                    host_function: host_function.clone(),
                                }))
                            }
                            Some(WorkerExecutorError::InvalidRequest { details }) => {
                                make_error(AgentError::InvalidRequest(details.clone()))
                            }
                            Some(WorkerExecutorError::PermissionDenied { details }) => {
                                make_error(AgentError::PermissionDenied(details.clone()))
                            }
                            Some(WorkerExecutorError::ReentrantCall { details }) => {
                                make_error(AgentError::ReentrantCall(details.clone()))
                            }
                            // Not a failure of the invocation: the storage refused the write
                            // because the shard has a new owner. Classified as an interrupt so
                            // the loop stops the agent without appending an `Error` entry to an
                            // oplog that is no longer this executor's to write.
                            Some(WorkerExecutorError::OplogFenced { .. }) => {
                                TrapType::Interrupt(InterruptKind::ShardLost)
                            }
                            Some(WorkerExecutorError::ParamTypeMismatch { details }) => {
                                make_error(AgentError::InvalidRequest(details.clone()))
                            }
                            Some(WorkerExecutorError::ValueMismatch { details }) => {
                                make_error(AgentError::InvalidRequest(details.clone()))
                            }
                            Some(WorkerExecutorError::InvocationFailed { error, .. }) => {
                                make_error(error.clone())
                            }
                            // Replay-corruption errors (`UnexpectedOplogEntry`)
                            // must be classified as a hard non-retriable failure
                            // so the worker is marked permanently failed rather
                            // than being retried under the default retry policy.
                            // `AgentError::InternalError` maps to
                            // `RetryDecision::None` in `fixed_decision_for_trap_type`.
                            //
                            // `WorkerExecutorError::Runtime` is intentionally NOT
                            // mapped here: it is also used as a generic transient
                            // error wrapper and must remain retriable via the
                            // default policy path (`AgentError::Unknown`).
                            Some(WorkerExecutorError::UnexpectedOplogEntry { divergence }) => {
                                make_error(AgentError::InternalError(divergence.to_string()))
                            }
                            _ => {
                                // A bare `?` on an oplog write inside an anyhow host function
                                // carries the `OplogError` itself, not its `WorkerExecutorError`
                                // form, so the fence is looked for along the chain as well. A
                                // payload error stays a retriable `Unknown`. After that, search
                                // the full error chain for ClassifiedHostError.
                                if error.chain().any(|cause| {
                                    matches!(
                                        cause.downcast_ref::<crate::services::oplog::OplogError>(),
                                        Some(crate::services::oplog::OplogError::Fenced(_))
                                    )
                                }) {
                                    TrapType::Interrupt(InterruptKind::ShardLost)
                                } else if let Some(classified) =
                                    error.downcast_ref::<ClassifiedHostError>().or_else(|| {
                                        error
                                            .chain()
                                            .find_map(|e| e.downcast_ref::<ClassifiedHostError>())
                                    })
                                {
                                    match classified.kind {
                                        HostFailureKind::Transient => make_error(
                                            AgentError::TransientError(classified.message.clone()),
                                        ),
                                        HostFailureKind::Permanent => make_error(
                                            AgentError::PermanentError(classified.message.clone()),
                                        ),
                                    }
                                } else {
                                    make_error(AgentError::Unknown(format!("{error:#}")))
                                }
                            }
                        },
                    },
                },
            },
        }
    }

    pub fn as_golem_error(&self, error_logs: &str) -> Option<WorkerExecutorError> {
        match self {
            TrapType::Interrupt(InterruptKind::Interrupt(_)) => Some(WorkerExecutorError::runtime(
                "Interrupted via the Golem API",
            )),
            // What a caller can act on: refresh the routing table and retry on the owner.
            TrapType::Interrupt(InterruptKind::ShardLost) => {
                Some(WorkerExecutorError::ShardingNotReady)
            }
            TrapType::Error { error, .. } => match error {
                AgentError::InvalidRequest(msg) => {
                    Some(WorkerExecutorError::invalid_request(msg.clone()))
                }
                AgentError::PermissionDenied(msg) => {
                    Some(WorkerExecutorError::permission_denied(msg.clone()))
                }
                AgentError::ReentrantCall(details) => Some(WorkerExecutorError::ReentrantCall {
                    details: details.clone(),
                }),
                AgentError::Cancelled => Some(WorkerExecutorError::InvocationCancelled),
                _ => Some(WorkerExecutorError::InvocationFailed {
                    error: error.clone(),
                    stderr: error_logs.to_string(),
                }),
            },
            TrapType::Exit => Some(WorkerExecutorError::runtime("Process exited")),
            _ => None,
        }
    }

    pub fn is_invocation_rejection(&self) -> bool {
        matches!(
            self,
            TrapType::Error {
                error: AgentError::InvalidRequest(_)
                    | AgentError::PermissionDenied(_)
                    | AgentError::ReentrantCall(_),
                ..
            }
        )
    }
}

/// Encapsulates a worker error with the number of retries already attempted.
///
/// This can be calculated by reading the (end of the) oplog, and passed around for making
/// decisions about retries/recovery.
#[derive(Clone, Debug)]
pub struct LastError {
    pub error: AgentError,
    pub stderr: String,
    pub retry_from: OplogIndex,
}

impl Display for LastError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error.to_string(&self.stderr))
    }
}

#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum LookupResult {
    New,
    Pending,
    Interrupted,
    Complete(Result<AgentInvocationOutput, WorkerExecutorError>),
}

impl LookupResult {
    /// The component revision that recorded a successful result.
    pub fn recorded_revision(&self) -> Option<ComponentRevision> {
        match self {
            Self::Complete(Ok(output)) => output.component_revision,
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct InvocationContext {
    pub trace_id: TraceId,
    pub spans: HashMap<SpanId, Arc<InvocationContextSpan>>,
    span_traces: HashMap<SpanId, (TraceId, Vec<String>)>,
    pub root: Arc<InvocationContextSpan>,
    pub trace_states: Vec<String>,
}

/// The stack of `span` and its parents.
pub fn span_stack(
    span: Arc<InvocationContextSpan>,
    trace_id: TraceId,
    trace_states: Vec<String>,
) -> InvocationContextStack {
    let mut spans = NEVec::new(span.clone());
    let mut current = span;
    while let Some(parent) = current.parent() {
        spans.push(parent.clone());
        current = parent;
    }
    InvocationContextStack {
        trace_id,
        spans,
        trace_states,
    }
}

impl InvocationContext {
    pub fn new(trace_id: Option<TraceId>) -> Self {
        let trace_id = trace_id.unwrap_or(TraceId::generate());
        let root = InvocationContextSpan::local().build();
        let mut spans = HashMap::new();
        spans.insert(root.span_id().clone(), root.clone());
        let span_traces = HashMap::from([(root.span_id().clone(), (trace_id.clone(), Vec::new()))]);
        Self {
            trace_id,
            spans,
            span_traces,
            root,
            trace_states: Vec::new(),
        }
    }

    pub fn from_stack(value: InvocationContextStack) -> Result<(Self, SpanId), String> {
        let root = value.spans.last().clone();
        let current_span_id = value.spans.first().span_id().clone();

        let mut spans = HashMap::new();
        for span in value.spans {
            spans.insert(span.span_id().clone(), span);
        }

        let span_traces = spans
            .keys()
            .cloned()
            .map(|span_id| {
                (
                    span_id,
                    (value.trace_id.clone(), value.trace_states.clone()),
                )
            })
            .collect();
        let result = Self {
            trace_id: value.trace_id,
            spans,
            span_traces,
            root,
            trace_states: value.trace_states,
        };

        Ok((result, current_span_id))
    }

    /// Switch to the new invocation context but keep the existing open spans
    pub fn switch_to(&mut self, new_invocation_context: InvocationContext) {
        self.trace_id = new_invocation_context.trace_id;
        self.trace_states = new_invocation_context.trace_states;
        for (span_id, origin) in new_invocation_context.span_traces {
            self.span_traces.entry(span_id).or_insert(origin);
        }

        let root_span_id = new_invocation_context.root.span_id();
        let mut reassigned = HashSet::new();
        let mut to_update = Vec::new();
        for (span_id, new_span) in &new_invocation_context.spans {
            // If we already have one of the new spans, we keep the old one and update the links
            // This can happen with circular RPC invocations.

            if !self.spans.contains_key(span_id) {
                to_update.push(new_span.clone()); // parent reference in this span may have to be replaced
                self.spans.insert(span_id.clone(), new_span.clone());
            } else {
                reassigned.insert(span_id); // references to this span must be updated
            }
        }

        for span in to_update {
            if let Some(parent) = span.parent()
                && reassigned.contains(parent.span_id())
            {
                let parent = self.spans.get(parent.span_id()).unwrap().clone();
                span.replace_parent(Some(parent));
            }
            if let Some(linked_context) = span.linked_context()
                && reassigned.contains(linked_context.span_id())
            {
                let linked_context = self.spans.get(linked_context.span_id()).unwrap().clone();
                span.add_link(linked_context);
            }
        }

        self.root = self.spans.get(root_span_id).unwrap().clone();
    }

    /// Checks whether the span given by `look_for` is a member of the invocation context stack
    /// starting from the span given by `current_span_id`.
    ///
    /// Linked span contexts are also taken into account.
    pub fn has_in_stack(&self, current_span_id: &SpanId, look_for: &SpanId) -> bool {
        let mut linked = Vec::new();
        let mut current = self.span(current_span_id).unwrap().clone();
        loop {
            let result = loop {
                if current.span_id() == look_for {
                    break true;
                }
                if let Some(linked_context) = current.linked_context() {
                    linked.push(linked_context.clone());
                }
                match current.parent() {
                    Some(parent) => {
                        current = parent;
                    }
                    None => break false,
                }
            };

            if !result {
                if let Some(linked_context) = linked.pop() {
                    current = linked_context;
                } else {
                    break false;
                }
            } else {
                break result;
            }
        }
    }

    pub fn get(&self, span_id: &SpanId) -> Result<Arc<InvocationContextSpan>, String> {
        Ok(self.span(span_id)?.clone())
    }

    pub fn start_span(
        &mut self,
        current_span_id: &SpanId,
        new_span_id: Option<SpanId>,
    ) -> Result<Arc<InvocationContextSpan>, String> {
        let current_span = self.span(current_span_id)?;
        let span = current_span.start_span(new_span_id);
        self.add_span(span.clone());
        self.span_traces.insert(
            span.span_id().clone(),
            (self.trace_id.clone(), self.trace_states.clone()),
        );
        Ok(span)
    }

    pub fn add_span(&mut self, span: Arc<InvocationContextSpan>) {
        self.span_traces
            .entry(span.span_id().clone())
            .or_insert_with(|| (self.trace_id.clone(), self.trace_states.clone()));
        self.spans.insert(span.span_id().clone(), span);
    }

    pub fn add_span_with_origin(
        &mut self,
        span: Arc<InvocationContextSpan>,
        trace_id: TraceId,
        trace_states: Vec<String>,
    ) {
        self.span_traces
            .entry(span.span_id().clone())
            .or_insert((trace_id, trace_states));
        self.spans.insert(span.span_id().clone(), span);
    }

    /// A copy without the spans that `omitted` names. The root, and the span `current_span_id`
    /// with its ancestors, always stay.
    pub fn without_spans(
        &self,
        current_span_id: &SpanId,
        omitted: impl Fn(&SpanId) -> bool,
    ) -> Self {
        let stack = std::iter::successors(self.spans.get(current_span_id).cloned(), |span| {
            span.parent()
        })
        .map(|span| span.span_id().clone())
        .collect::<HashSet<_>>();
        let stays = |span_id: &SpanId| {
            span_id == self.root.span_id() || stack.contains(span_id) || !omitted(span_id)
        };
        Self {
            trace_id: self.trace_id.clone(),
            spans: self
                .spans
                .iter()
                .filter(|(span_id, _)| stays(span_id))
                .map(|(span_id, span)| (span_id.clone(), span.clone()))
                .collect(),
            span_traces: self
                .span_traces
                .iter()
                .filter(|(span_id, _)| stays(span_id))
                .map(|(span_id, origin)| (span_id.clone(), origin.clone()))
                .collect(),
            root: self.root.clone(),
            trace_states: self.trace_states.clone(),
        }
    }

    pub fn span_origin(&self, span_id: &SpanId) -> Option<(TraceId, Vec<String>)> {
        self.span_traces.get(span_id).cloned()
    }

    /// The trace states of the trace in which the span started, without copying them.
    pub fn span_trace_states(&self, span_id: &SpanId) -> Option<&[String]> {
        self.span_traces
            .get(span_id)
            .map(|(_, trace_states)| trace_states.as_slice())
    }

    /// Removes the span `span_id` and returns it. `None` when the context does not have it.
    pub fn finish_span(&mut self, span_id: &SpanId) -> Option<Arc<InvocationContextSpan>> {
        let span = self.spans.remove(span_id)?;
        self.span_traces.remove(span_id);
        Some(span)
    }

    pub fn add_link(&self, span_id: &SpanId, target_span_id: &SpanId) -> Result<(), String> {
        let span = self.span(span_id)?;
        let target_span = self.span(target_span_id)?;
        span.add_link(target_span.clone());
        Ok(())
    }

    /// Gets the attribute value for the given key for the given span.
    ///
    /// When `inherit` is true, the attribute is looked up in the parent spans
    /// if it is not found in the current span. The first match is returned.
    ///
    /// When `inherit` is false only the current span is searched.
    ///
    /// For linked invocation contexts, if the attribute is not found
    /// in the current span and `inherit` is true, the attribute is looked
    /// up in the linked context before going up the parent chain. The linked
    /// context's parent chain is not searched.
    pub fn get_attribute(
        &self,
        span_id: &SpanId,
        key: &str,
        inherit: bool,
    ) -> Result<Option<AttributeValue>, String> {
        let span = self.span(span_id)?;
        Ok(span.get_attribute(key, inherit))
    }

    pub fn get_attribute_chain(
        &self,
        span_id: &SpanId,
        key: &str,
    ) -> Result<Option<Vec<AttributeValue>>, String> {
        let span = self.span(span_id)?;
        Ok(span.get_attribute_chain(key))
    }

    pub fn get_attributes(
        &self,
        span_id: &SpanId,
        inherit: bool,
    ) -> Result<BTreeMap<String, Vec<AttributeValue>>, String> {
        let span = self.span(span_id)?;
        Ok(span.get_attributes(inherit))
    }

    pub fn set_attribute(
        &self,
        span_id: &SpanId,
        key: String,
        value: AttributeValue,
    ) -> Result<(), String> {
        let span = self.span(span_id)?;
        span.set_attribute(key, value);
        Ok(())
    }

    pub fn get_stack(&self, current_span_id: &SpanId) -> Result<InvocationContextStack, String> {
        Ok(span_stack(
            self.span(current_span_id)?.clone(),
            self.trace_id.clone(),
            self.trace_states.clone(),
        ))
    }

    /// Clones every element of the stack of the span `current`, and sets the inherited flag to true
    /// on them, without changing the original spans. This invocation context does not need to have
    /// `current`: the span of a guest resource can belong to another invocation.
    pub fn clone_as_inherited_stack(
        &self,
        mut current: Arc<InvocationContextSpan>,
    ) -> InvocationContextStack {
        let mut clones = HashMap::new();
        let mut result = Vec::new();
        loop {
            let clone = current.as_inherited();
            clones.insert(clone.span_id().clone(), clone.clone());
            result.push(clone);

            match current.parent() {
                Some(parent) => {
                    current = parent;
                }
                None => break,
            }
        }
        for span in &result {
            if let Some(parent) = span.parent() {
                let parent_id = parent.span_id();
                let parent_clone = clones.get(parent_id).unwrap();
                span.replace_parent(Some(parent_clone.clone()));
            }
        }
        InvocationContextStack {
            trace_id: self.trace_id.clone(),
            spans: NEVec::try_from_vec(result).unwrap(), // result is always non-empty
            trace_states: self.trace_states.clone(),
        }
    }

    fn span(&self, span_id: &SpanId) -> Result<&Arc<InvocationContextSpan>, String> {
        self.spans
            .get(span_id)
            .ok_or_else(|| format!("Span {span_id} not found"))
    }
}

impl Debug for InvocationContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "InvocationContext trace_id={}", self.trace_id)?;
        writeln!(f, "  root span id={}", self.root.span_id())?;
        for span in self.spans.values() {
            writeln!(
                f,
                "  span {} parent={}: {}",
                span.span_id(),
                span.parent()
                    .map(|parent| parent.span_id().to_string())
                    .unwrap_or("none".to_string()),
                span.get_attributes(true)
                    .iter()
                    .map(|(key, values)| format!(
                        "{key}=[{}]",
                        values
                            .iter()
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::RetryDecision;
    use test_r::test;

    #[test]
    fn env_overlay_replaces_owner_env_but_never_golem_variables() {
        let agent_id = AgentId::from_parts(7, 3);
        let mut env = vec![
            ("TERM".to_string(), "a".to_string()),
            ("HOME".to_string(), "/home/owner".to_string()),
            ("TMPDIR".to_string(), "/tmp/owner".to_string()),
        ];
        AgentConfig::enrich_env(
            &mut env,
            &agent_id,
            None,
            &None,
            Some(golem_common::model::component::ComponentRevision::INITIAL),
        );
        let overlay = [
            ("TERM", "b"),
            ("COLUMNS", "132"),
            ("GOLEM_AGENT_ID", "forged"),
            ("GOLEM_CUSTOM", "forged"),
            ("TMPDIR", "/forged"),
            ("TOOL_TMP", "/forged"),
            ("TOOL_CONFIG", "/forged"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();

        AgentConfig::apply_env_overlay(&mut env, &overlay);

        let value = |name: &str| {
            let values = env
                .iter()
                .filter(|(entry, _)| entry == name)
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>();
            assert!(values.len() <= 1, "{name} appears more than once: {env:?}");
            values.first().copied()
        };
        assert_eq!(value("TERM"), Some("b"));
        assert_eq!(value("COLUMNS"), Some("132"));
        assert_eq!(value("HOME"), Some("/home/owner"));
        assert_eq!(value("GOLEM_AGENT_ID"), Some(agent_id.to_string().as_str()));
        assert_eq!(
            value("GOLEM_COMPONENT_REVISION"),
            Some(
                golem_common::model::component::ComponentRevision::INITIAL
                    .to_string()
                    .as_str()
            )
        );
        assert_eq!(value("GOLEM_CUSTOM"), None);
        assert_eq!(value("TMPDIR"), Some("/tmp/owner"));
        assert_eq!(value("TOOL_TMP"), None);
        assert_eq!(value("TOOL_CONFIG"), None);

        AgentConfig::enrich_env(&mut env, &agent_id, None, &None, None);
        assert!(
            !env.iter()
                .any(|(name, _)| name == "GOLEM_COMPONENT_REVISION")
        );
        assert!(
            env.iter().any(|(name, value)| {
                name == "GOLEM_AGENT_ID" && value == &agent_id.to_string()
            })
        );
    }

    #[test]
    async fn loading_interrupt_wakes_existing_and_late_subscribers() {
        let mut status =
            super::ExecutionStatus::loading(golem_common::model::agent::AgentMode::Durable);
        let existing = status.create_await_interrupt_signal();
        let kind =
            golem_common::model::InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
        let signal = match &status {
            ExecutionStatus::Loading {
                interrupt_signal, ..
            } => interrupt_signal.clone(),
            _ => unreachable!(),
        };
        assert!(status.publish_interrupt(
            kind,
            Arc::new(tokio::sync::broadcast::channel(1).0),
            Some(&signal)
        ));
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), existing)
                .await
                .unwrap(),
            kind
        );
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                status.create_await_interrupt_signal()
            )
            .await
            .unwrap(),
            kind
        );
    }
    use tracing::info;

    #[test]
    fn wrapped_replay_jump_remains_an_interrupt() {
        let error = anyhow::Error::new(WorkerExecutorError::Interrupted {
            kind: InterruptKind::Jump,
        })
        .context("durable call recovery");
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &error,
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );
        assert!(matches!(trap, TrapType::Interrupt(InterruptKind::Jump)));
    }

    #[test]
    fn monthly_http_budget_suspends_durable_agents() {
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::anyhow!(
                golem_service_base::error::worker_executor::GolemSpecificWasmTrap::WorkerMonthlyHttpCallBudgetExhausted
            ),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        assert!(matches!(
            trap,
            TrapType::Interrupt(InterruptKind::Suspend(_))
        ));
    }

    /// The contract every fenced host-call site depends on: a fence that escapes a host function
    /// as an `anyhow` error must classify as `ShardLost`, so the loop gives the agent up instead
    /// of appending an `Error` entry to the very oplog that refused the write.
    #[test]
    fn a_fenced_oplog_write_escaping_a_host_call_classifies_as_shard_lost() {
        let fence = crate::services::oplog::OplogFence {
            agent_id: golem_common::model::AgentId::from_parts(7, 1),
            expected_epoch: golem_common::model::ShardEpoch(7),
            actual_epoch: Some(golem_common::model::ShardEpoch(8)),
        };

        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::anyhow!(WorkerExecutorError::from(
                crate::services::oplog::OplogError::Fenced(fence)
            )),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        assert!(
            matches!(trap, TrapType::Interrupt(InterruptKind::ShardLost)),
            "a fenced write must be an interrupt, got {trap:?}"
        );
    }

    /// The deliberate other half: an entry whose payload could not be built is not a fence.
    /// Classifying it as `ShardLost` would hand an agent to another executor over a failure that
    /// has nothing to do with who owns it.
    #[test]
    fn an_oplog_payload_failure_does_not_give_up_the_agent() {
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::anyhow!(WorkerExecutorError::from(
                crate::services::oplog::OplogError::Payload("payload too large".to_string())
            )),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        assert!(
            !matches!(trap, TrapType::Interrupt(InterruptKind::ShardLost)),
            "a payload failure must not be treated as a lost shard, got {trap:?}"
        );
    }

    fn fence_for(agent_id: &str) -> crate::services::oplog::OplogFence {
        crate::services::oplog::OplogFence {
            agent_id: crate::test_agent_id(agent_id),
            expected_epoch: golem_common::model::ShardEpoch(7),
            actual_epoch: Some(golem_common::model::ShardEpoch(8)),
        }
    }

    /// The same contract for a host function that puts a bare `?` on an oplog write: the error is
    /// the `OplogError` itself, possibly under context, and still has to read as a lost shard.
    #[test]
    fn a_bare_fenced_oplog_error_escaping_a_host_call_classifies_as_shard_lost() {
        let bare = anyhow::Error::from(crate::services::oplog::OplogError::Fenced(fence_for(
            "bare-fenced-host-call",
        )));
        let with_context = anyhow::Error::from(crate::services::oplog::OplogError::Fenced(
            fence_for("bare-fenced-host-call"),
        ))
        .context("ending durable function");

        for error in [bare, with_context] {
            let trap = TrapType::from_error::<crate::workerctx::default::Context>(
                &error,
                OplogIndex::INITIAL,
                AgentMode::Durable,
            );
            assert!(
                matches!(trap, TrapType::Interrupt(InterruptKind::ShardLost)),
                "a bare fenced oplog error must be an interrupt, got {trap:?}"
            );
        }
    }

    #[test]
    fn a_bare_oplog_payload_error_is_not_shard_lost() {
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::Error::from(crate::services::oplog::OplogError::Payload(
                "payload too large".to_string(),
            )),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        assert!(
            !matches!(trap, TrapType::Interrupt(InterruptKind::ShardLost)),
            "a bare payload failure must stay an ordinary failure, got {trap:?}"
        );
    }

    #[test]
    fn semantic_trap_retry_override_carries_retry_point() {
        use crate::durable_host::durability::{
            ClassifiedHostError, HostFailureKind, SemanticTrapRetryOverride,
            SemanticTrapRetryOverrideMarker, SemanticTrapRetryVerdict,
        };
        use golem_common::model::RetryPolicyState;

        let carried_retry_from = OplogIndex::from_u64(42);
        let ambient_fallback_retry_from = OplogIndex::from_u64(7);
        let error = anyhow::Error::new(SemanticTrapRetryOverrideMarker {
            payload: SemanticTrapRetryOverride {
                retry_from: carried_retry_from,
                policy_name: "manifest-5xx-retry".to_string(),
                verdict: SemanticTrapRetryVerdict::Retry(std::time::Duration::from_secs(1)),
                retry_policy_state: RetryPolicyState::Counter(1),
            },
            inner: anyhow::Error::new(ClassifiedHostError {
                kind: HostFailureKind::Transient,
                message: "HTTP response status 500 matched user-defined retry policy".to_string(),
            }),
        });

        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &error,
            ambient_fallback_retry_from,
            AgentMode::Durable,
        );

        assert!(matches!(
            trap,
            TrapType::Error {
                error: AgentError::TransientError(_),
                retry_from,
                ..
            } if retry_from == carried_retry_from
        ));
    }

    #[test]
    fn deterministic_guest_traps_are_never_retried() {
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::Error::new(wasmtime::Trap::UnreachableCodeReached)
                .context("guest-requested trap: reservation failed"),
            OplogIndex::from_u64(37),
            AgentMode::Durable,
        );
        assert!(matches!(&trap, TrapType::Error {
            error: AgentError::DeterministicTrap(message),
            retry_from,
            ..
        } if message.contains("reservation failed") && *retry_from == OplogIndex::from_u64(37)));
        assert_eq!(
            crate::durable_host::DurableWorkerCtx::<crate::workerctx::default::Context>::fixed_decision_for_trap_type(&trap),
            Some(RetryDecision::None)
        );
    }

    #[test]
    fn uncaught_guest_exceptions_and_gc_traps_are_deterministic() {
        let engine = wasmtime::Engine::new(
            &golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache(),
        )
        .unwrap();
        for (wat, expected) in [
            (
                r#"(module
                (tag $thrown (param i32))
                (func (export "run") (throw $thrown (i32.const 7))))"#,
                None,
            ),
            (
                r#"(module (type $s (struct))
                    (func (export "run")
                        (drop (ref.cast (ref $s) (ref.i31 (i32.const 1))))))"#,
                Some(Trap::CastFailure),
            ),
            (
                r#"(module (type $a (array (mut i32)))
                    (func (export "run")
                        (drop (array.get $a (array.new_default $a (i32.const 1)) (i32.const 1)))))"#,
                Some(Trap::ArrayOutOfBounds),
            ),
            (
                r#"(module (type $a (array (mut i64)))
                    (func (export "run")
                        (drop (array.new_default $a (i32.const -1)))))"#,
                Some(Trap::AllocationTooLarge),
            ),
        ] {
            let module = wasmtime::Module::new(&engine, wat).unwrap();
            let mut store = wasmtime::Store::new(&engine, ());
            store.set_fuel(u64::MAX).unwrap();
            store.set_epoch_deadline(u64::MAX);
            let instance = wasmtime::Instance::new(&mut store, &module, &[]).unwrap();
            let error = instance
                .get_typed_func::<(), ()>(&mut store, "run")
                .unwrap()
                .call(&mut store, ())
                .unwrap_err();
            if let Some(expected) = expected {
                assert_eq!(error.downcast_ref::<Trap>(), Some(&expected));
            }
            assert!(
                crate::worker::invocation::permanent_tool_guest_trap(&error).is_some(),
                "guest failure must be permanent at a tool boundary: {error:#}"
            );

            let trap = TrapType::from_error::<crate::workerctx::default::Context>(
                &anyhow::Error::from(error),
                OplogIndex::from_u64(11),
                AgentMode::Durable,
            );
            assert!(matches!(&trap, TrapType::Error {
            error: AgentError::DeterministicTrap(_),
            retry_from,
            ..
        } if *retry_from == OplogIndex::from_u64(11)));
            assert_eq!(
            crate::durable_host::DurableWorkerCtx::<crate::workerctx::default::Context>::fixed_decision_for_trap_type(&trap),
            Some(RetryDecision::None)
        );
        }
    }

    #[test]
    fn unexpected_oplog_entry_is_non_retriable_internal_error() {
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::Error::from(
                golem_service_base::error::worker_executor::WorkerExecutorError::unexpected_oplog_entry(OplogIndex::from_u64(3),
                    "OplogEntry::Start",
                    "End { .. }",
                ),
            ),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        match trap {
            TrapType::Error {
                error: AgentError::InternalError(ref msg),
                ..
            } => {
                assert!(
                    msg.contains("Unexpected oplog entry at 3"),
                    "unexpected message: {msg}"
                );
                assert!(msg.contains("OplogEntry::Start"));
                assert!(msg.contains("End"));
            }
            other => panic!("expected TrapType::Error(AgentError::InternalError), got {other:?}"),
        }

        let decision = crate::durable_host::DurableWorkerCtx::<
            crate::workerctx::default::Context,
        >::fixed_decision_for_trap_type(&trap);
        assert_eq!(decision, Some(RetryDecision::None));
    }

    #[test]
    fn a_fenced_oplog_write_is_a_lost_shard_and_is_never_retried() {
        let agent_id = AgentId::from_parts(7, 2);
        let trap = TrapType::from_worker_executor_error::<crate::workerctx::default::Context>(
            golem_service_base::error::worker_executor::WorkerExecutorError::oplog_fenced(
                agent_id,
                3,
                Some(4),
            ),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        // An interrupt, not an error: no `Error` entry may be appended to an oplog that belongs
        // to another executor now.
        assert!(matches!(
            trap,
            TrapType::Interrupt(InterruptKind::ShardLost)
        ));

        // Callers are told what they can act on, which is the same thing as for a lapsed lease.
        assert!(matches!(
            trap.as_golem_error(""),
            Some(WorkerExecutorError::ShardingNotReady)
        ));

        // And it is never retried in place - that would reopen the oplog at the stale epoch.
        let decision = crate::durable_host::DurableWorkerCtx::<
            crate::workerctx::default::Context,
        >::fixed_decision_for_trap_type(&trap);
        assert_eq!(decision, Some(RetryDecision::None));
    }

    /// A reentrant call that the target ended before it started is a rejection of that
    /// invocation, never retried, and its awaiters see the typed error, not a failed invocation.
    #[test]
    fn reentrant_call_is_a_non_retriable_invocation_rejection() {
        let error =
            WorkerExecutorError::reentrant_call(&golem_common::model::AgentId::from_parts(7, 3));
        let trap = TrapType::from_worker_executor_error::<crate::workerctx::default::Context>(
            error.clone(),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        assert!(matches!(
            trap,
            TrapType::Error {
                error: AgentError::ReentrantCall(_),
                ..
            }
        ));
        assert_eq!(trap.as_golem_error(""), Some(error));
        assert!(trap.is_invocation_rejection());
        let decision = crate::durable_host::DurableWorkerCtx::<
            crate::workerctx::default::Context,
        >::fixed_decision_for_trap_type(&trap);
        assert_eq!(decision, Some(RetryDecision::None));
    }

    #[test]
    fn permission_denied_is_a_non_retriable_invocation_rejection() {
        let trap = TrapType::from_worker_executor_error::<crate::workerctx::default::Context>(
            golem_service_base::error::worker_executor::WorkerExecutorError::permission_denied(
                "card-revoked: scope root was revoked while the invocation was queued",
            ),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        assert!(matches!(
            trap,
            TrapType::Error {
                error: AgentError::PermissionDenied(ref details),
                ..
            } if details.starts_with("card-revoked:")
        ));

        assert!(matches!(
            trap.as_golem_error(""),
            Some(WorkerExecutorError::PermissionDenied { details })
                if details.starts_with("card-revoked:")
        ));
        assert!(trap.is_invocation_rejection());

        let decision = crate::durable_host::DurableWorkerCtx::<
            crate::workerctx::default::Context,
        >::fixed_decision_for_trap_type(&trap);
        assert_eq!(decision, Some(RetryDecision::None));
    }

    #[test]
    fn a_speculative_replay_keeps_only_the_retry_of_a_trap_that_every_invocation_retries() {
        let error = |error: AgentError| TrapType::Error {
            error,
            retry_from: OplogIndex::INITIAL,
            semantic_trap_retry_override: None,
            provenance: crate::model::FailureProvenance::Host,
        };
        let retry = |trap: &TrapType| {
            crate::durable_host::DurableWorkerCtx::<crate::workerctx::default::Context>::speculative_retry(trap)
        };

        assert_eq!(
            [
                retry(&error(AgentError::OutOfMemory)),
                retry(&error(AgentError::InternalError("diverged".to_string()))),
                retry(&error(AgentError::Unknown("transient".to_string()))),
                retry(&error(AgentError::TransientError("transient".to_string()))),
                retry(&error(AgentError::StackOverflow)),
                retry(&TrapType::Interrupt(InterruptKind::Restart)),
                retry(&TrapType::Exit),
            ],
            [
                Some(RetryDecision::ReacquirePermits),
                None,
                None,
                None,
                None,
                None,
                None,
            ]
        );
    }

    #[test]
    fn runtime_error_falls_back_to_unknown_and_is_policy_retriable() {
        // `WorkerExecutorError::Runtime` is a generic transient-error wrapper.
        // It must not be classified as `InternalError` (non-retriable); it
        // must fall through to `AgentError::Unknown` so the configured retry
        // policy applies.
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::Error::from(
                golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                    "transient oplog write failure",
                ),
            ),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        match trap {
            TrapType::Error {
                error: AgentError::Unknown(_),
                ..
            } => {}
            other => panic!("expected TrapType::Error(AgentError::Unknown), got {other:?}"),
        }

        // `AgentError::Unknown` has no fixed decision; the policy path applies.
        let decision = crate::durable_host::DurableWorkerCtx::<
            crate::workerctx::default::Context,
        >::fixed_decision_for_trap_type(&trap);
        assert_eq!(decision, None);
    }

    #[test]
    fn unexpected_oplog_entry_survives_anyhow_round_trip_and_stays_non_retriable() {
        // The HTTP/RPC/websocket replay paths return
        // `wasmtime::Error::from(WorkerExecutorError::...)`. The error then
        // flows through `From<anyhow::Error> for WorkerExecutorError`
        // (golem-service-base/src/error/worker_executor.rs). That `From` impl
        // preserves the original `WorkerExecutorError` if it is still reachable
        // in the error chain, so replay-corruption typing is not lost. This
        // test pins down that round-trip and the resulting non-retriable
        // classification.
        let wasmtime_error = wasmtime::Error::from(
            golem_service_base::error::worker_executor::WorkerExecutorError::unexpected_oplog_entry(
                OplogIndex::from_u64(3),
                "OplogEntry::Start",
                "Cancelled { .. }",
            ),
        );
        let anyhow_error: anyhow::Error = wasmtime_error.into();
        let preserved: golem_service_base::error::worker_executor::WorkerExecutorError =
            anyhow_error.into();
        assert!(matches!(
            preserved,
            golem_service_base::error::worker_executor::WorkerExecutorError::UnexpectedOplogEntry { .. }
        ));

        // Now classify it the way the invocation loop does.
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::Error::from(preserved),
            OplogIndex::INITIAL,
            AgentMode::Durable,
        );

        match trap {
            TrapType::Error {
                error: AgentError::InternalError(_),
                ..
            } => {}
            other => panic!("expected TrapType::Error(AgentError::InternalError), got {other:?}"),
        }

        let decision = crate::durable_host::DurableWorkerCtx::<
            crate::workerctx::default::Context,
        >::fixed_decision_for_trap_type(&trap);
        assert_eq!(decision, Some(RetryDecision::None));
    }

    #[test]
    fn monthly_http_budget_fails_ephemeral_agents_without_suspend() {
        let trap = TrapType::from_error::<crate::workerctx::default::Context>(
            &anyhow::anyhow!(
                golem_service_base::error::worker_executor::GolemSpecificWasmTrap::WorkerMonthlyHttpCallBudgetExhausted
            ),
            OplogIndex::INITIAL,
            AgentMode::Ephemeral,
        );

        assert!(matches!(
            trap,
            TrapType::Error {
                error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError { reason }),
                ..
            } if reason == "monthly HTTP budget exhausted"
        ));
    }

    fn example_trace_id_1() -> TraceId {
        TraceId::from_string("4bf92f3577b34da6a3ce929d0e0e4736").unwrap()
    }

    fn example_trace_id_2() -> TraceId {
        TraceId::from_string("4bf92f3577b34da6a3ce929d0e0e4737").unwrap()
    }

    fn example_span_id_1() -> SpanId {
        SpanId::from_string("cddd89c618fb7bf3").unwrap()
    }

    fn example_span_id_2() -> SpanId {
        SpanId::from_string("00f067aa0ba902b7").unwrap()
    }

    fn example_span_id_3() -> SpanId {
        SpanId::from_string("d0fa4a9110f2dcab").unwrap()
    }

    fn example_span_id_4() -> SpanId {
        SpanId::from_string("4a840260c6879c88").unwrap()
    }

    fn example_span_id_5() -> SpanId {
        SpanId::from_string("04d81050b3163556").unwrap()
    }

    fn example_span_id_6() -> SpanId {
        SpanId::from_string("b7027ded25941641").unwrap()
    }

    fn example_span_id_7() -> SpanId {
        SpanId::from_string("b7027ded25941642").unwrap()
    }

    fn s(s: &str) -> AttributeValue {
        AttributeValue::String(s.to_string())
    }

    // span1 -> span2 -> span5 -> span6
    // span3 -> span4 /
    fn example_stack_1() -> InvocationContextStack {
        let timestamp = Timestamp::from(1724701930000);

        let root_span = InvocationContextSpan::external_parent(example_span_id_1());
        let trace_states = vec!["state1=x".to_string(), "state2=y".to_string()];

        let span2 = InvocationContextSpan::local()
            .with_start(timestamp)
            .with_span_id(example_span_id_2())
            .with_parent(root_span.clone())
            .with_inherited(true)
            .build();
        span2.set_attribute("x".to_string(), AttributeValue::String("1".to_string()));
        span2.set_attribute("y".to_string(), AttributeValue::String("2".to_string()));

        let span3 = InvocationContextSpan::local()
            .with_start(timestamp)
            .with_span_id(example_span_id_3())
            .build();
        span3.set_attribute("w".to_string(), AttributeValue::String("4".to_string()));

        let span4 = InvocationContextSpan::local()
            .with_start(timestamp)
            .with_span_id(example_span_id_4())
            .with_parent(span3)
            .build();
        span4.set_attribute("y".to_string(), AttributeValue::String("22".to_string()));

        let span5 = InvocationContextSpan::local()
            .with_start(timestamp)
            .with_span_id(example_span_id_5())
            .with_parent(span2.clone())
            .with_linked_context(span4)
            .build();
        span5.set_attribute("x".to_string(), AttributeValue::String("11".to_string()));
        span5.set_attribute("z".to_string(), AttributeValue::String("3".to_string()));

        let span6 = InvocationContextSpan::local()
            .with_start(timestamp)
            .with_span_id(example_span_id_6())
            .with_parent(span5.clone())
            .build();
        span6.set_attribute("z".to_string(), AttributeValue::String("33".to_string()));
        span6.set_attribute("a".to_string(), AttributeValue::String("0".to_string()));

        let mut stack = InvocationContextStack::new(example_trace_id_1(), root_span, trace_states);
        stack.push(span2);
        stack.push(span5);
        stack.push(span6);

        stack
    }

    #[test]
    fn test_hash() {
        let agent_id = AgentId::from_parts(7, 0x2C1_2379_4FFF_4FA2_AA09_A4D9);
        let hash = ShardId::hash_agent_id(&agent_id);
        info!("hash: {:?}", hash);
        assert_eq!(hash, 6351323600677106773);
    }

    #[test]
    fn has_in_stack() {
        let stack = example_stack_1();
        let (ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        assert!(ctx.has_in_stack(&current_id, &example_span_id_1()));
        assert!(ctx.has_in_stack(&current_id, &example_span_id_2()));
        assert!(ctx.has_in_stack(&current_id, &example_span_id_3()));
        assert!(ctx.has_in_stack(&current_id, &example_span_id_4()));
        assert!(ctx.has_in_stack(&current_id, &example_span_id_5()));
        assert!(ctx.has_in_stack(&current_id, &example_span_id_6()));
        assert!(!ctx.has_in_stack(&current_id, &example_span_id_7()));
    }

    #[test]
    fn start_span() {
        let stack = example_stack_1();
        let (mut ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let span7 = ctx
            .start_span(&current_id, Some(example_span_id_7()))
            .unwrap();
        assert_eq!(span7.span_id(), &example_span_id_7());
        assert_eq!(span7.parent().unwrap().span_id(), &example_span_id_6());
    }

    #[test]
    fn finish_span() {
        let stack = example_stack_1();
        let (mut ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let span7 = ctx
            .start_span(&current_id, Some(example_span_id_7()))
            .unwrap();
        ctx.finish_span(span7.span_id()).unwrap();
        assert!(ctx.get_stack(span7.span_id()).is_err());
    }

    #[test]
    fn get_attribute_no_inherited() {
        let stack = example_stack_1();
        let (ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let x = ctx.get_attribute(&current_id, "x", false).unwrap();
        let y = ctx.get_attribute(&current_id, "y", false).unwrap();
        let z = ctx.get_attribute(&current_id, "z", false).unwrap();
        let w = ctx.get_attribute(&current_id, "w", false).unwrap();
        let a = ctx.get_attribute(&current_id, "a", false).unwrap();

        assert_eq!(x, None);
        assert_eq!(y, None);
        assert_eq!(z, Some(AttributeValue::String("33".to_string())));
        assert_eq!(w, None);
        assert_eq!(a, Some(AttributeValue::String("0".to_string())));
    }

    #[test]
    fn get_attribute() {
        let stack = example_stack_1();
        let (ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let x = ctx.get_attribute(&current_id, "x", true).unwrap();
        let y = ctx.get_attribute(&current_id, "y", true).unwrap();
        let z = ctx.get_attribute(&current_id, "z", true).unwrap();
        let w = ctx.get_attribute(&current_id, "w", true).unwrap();
        let a = ctx.get_attribute(&current_id, "a", true).unwrap();

        assert_eq!(x, Some(s("11"))); // found in the parent chain
        assert_eq!(y, Some(s("22"))); // overridden by the linked context
        assert_eq!(z, Some(s("33"))); // found in current
        assert_eq!(w, None); // defined in the linked context's parent span, not returned here
        assert_eq!(a, Some(s("0"))); // found in current
    }

    #[test]
    fn get_attribute_chain() {
        let stack = example_stack_1();
        let (ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let x = ctx.get_attribute_chain(&current_id, "x").unwrap();
        let y = ctx.get_attribute_chain(&current_id, "y").unwrap();
        let z = ctx.get_attribute_chain(&current_id, "z").unwrap();
        let w = ctx.get_attribute_chain(&current_id, "w").unwrap();
        let a = ctx.get_attribute_chain(&current_id, "a").unwrap();

        assert_eq!(x, Some(vec![s("11"), s("1")]));
        assert_eq!(y, Some(vec![s("22"), s("2")]));
        assert_eq!(z, Some(vec![s("33"), s("3")]));
        assert_eq!(w, None);
        assert_eq!(a, Some(vec![s("0")]));
    }

    #[test]
    fn get_attributes() {
        let stack = example_stack_1();
        let (ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let attributes = ctx.get_attributes(&current_id, true).unwrap();

        assert_eq!(
            attributes.into_iter().collect::<Vec<_>>(),
            vec![
                ("a".to_string(), vec![s("0")]),
                ("x".to_string(), vec![s("11"), s("1")]),
                ("y".to_string(), vec![s("22"), s("2")]),
                ("z".to_string(), vec![s("33"), s("3")]),
            ]
        );
    }

    #[test]
    fn get_stack() {
        let stack = example_stack_1();
        let (ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let stack = ctx.get_stack(&current_id).unwrap();

        assert_eq!(stack.spans.len().get(), 4);
        assert_eq!(stack.spans[0].span_id(), &example_span_id_6());
        assert_eq!(stack.spans[1].span_id(), &example_span_id_5());
        assert_eq!(stack.spans[2].span_id(), &example_span_id_2());
        assert_eq!(stack.spans[3].span_id(), &example_span_id_1());
    }

    #[test]
    fn clone_as_inherited_stack() {
        let stack = example_stack_1();
        let (ctx, current_id) = InvocationContext::from_stack(stack).unwrap();

        let inherited_stack = ctx.clone_as_inherited_stack(ctx.get(&current_id).unwrap());
        let original_stack = ctx.get_stack(&current_id).unwrap();

        assert_eq!(inherited_stack.spans.len().get(), 4);
        assert_eq!(inherited_stack.spans[0].span_id(), &example_span_id_6());
        assert!(inherited_stack.spans[0].inherited());
        assert_eq!(inherited_stack.spans[1].span_id(), &example_span_id_5());
        assert!(inherited_stack.spans[1].inherited());
        assert_eq!(inherited_stack.spans[2].span_id(), &example_span_id_2());
        assert!(inherited_stack.spans[2].inherited());
        assert_eq!(inherited_stack.spans[3].span_id(), &example_span_id_1());
        assert!(inherited_stack.spans[3].inherited());

        assert_eq!(original_stack.spans.len().get(), 4);
        assert!(!original_stack.spans[0].inherited());
        assert!(!original_stack.spans[1].inherited());
        assert!(original_stack.spans[2].inherited());
        assert!(original_stack.spans[3].inherited());
    }

    #[test]
    fn switch_to() {
        let stack1 = example_stack_1();
        let (mut ctx, _current_id) = InvocationContext::from_stack(stack1.clone()).unwrap();
        let retained_span_id = stack1.spans.last().span_id().clone();
        let retained_origin = ctx.span_origin(&retained_span_id).unwrap();

        let mut stack2 = InvocationContextStack::new(
            example_trace_id_2(),
            stack1.spans.last().clone(),
            vec!["state3=z".to_string()],
        );
        let span7 = InvocationContextSpan::local()
            .with_span_id(example_span_id_7())
            .with_parent(stack1.spans.first().clone())
            .build();
        span7.set_attribute("a".to_string(), AttributeValue::String("00".to_string()));
        stack2.push(span7);

        let (ctx2, current_id2) = InvocationContext::from_stack(stack2).unwrap();
        ctx.switch_to(ctx2);

        assert_eq!(ctx.trace_id, example_trace_id_2());
        assert_eq!(ctx.trace_states, vec!["state3=z".to_string()]);
        assert_eq!(ctx.root.span_id(), &example_span_id_1());
        assert_eq!(ctx.span_origin(&retained_span_id), Some(retained_origin));

        let x = ctx.get_attribute_chain(&current_id2, "x").unwrap();
        let y = ctx.get_attribute_chain(&current_id2, "y").unwrap();
        let z = ctx.get_attribute_chain(&current_id2, "z").unwrap();
        let w = ctx.get_attribute_chain(&current_id2, "w").unwrap();
        let a = ctx.get_attribute_chain(&current_id2, "a").unwrap();

        assert_eq!(x, Some(vec![s("11"), s("1")]));
        assert_eq!(y, Some(vec![s("22"), s("2")]));
        assert_eq!(z, Some(vec![s("33"), s("3")]));
        assert_eq!(w, None);
        assert_eq!(a, Some(vec![s("00"), s("0")]));
    }
}
