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
use crate::workerctx::EntityCallIdentity;
use golem_common::base_model::{InvocationAncestors, ParentInvocation};
use golem_common::model::caller::{Caller, Principal};

impl PrimaryInvocationBody {
    pub(crate) fn invocation(&self) -> &crate::worker::owner_lane::OwnerInvocationId {
        self.registration.invocation()
    }

    /// Ends the primary invocation in the owner's call graph.
    pub(crate) fn complete(self) {
        drop(self.registration);
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Installs the entity invocation that this Store runs, with the identity of its call, or
    /// removes the invocation with that identity. The caller and the tool that a middleware layer
    /// wraps enter with the invocation, before the Store starts the component, so that code which
    /// runs while the component starts reads the caller and calls out as the wrapped tool too. Both
    /// leave with the invocation, so that the code of the call never runs without them.
    pub fn set_entity_invocation_scope(
        &mut self,
        scope: Option<(EntityInvocationScope, EntityCallIdentity)>,
    ) -> Result<(), WorkerExecutorError> {
        let (scope, identity) = scope.unzip();
        match (&self.runtime, &self.entity_invocation_scope, &scope) {
            (OwnerRuntime::Agent, _, Some(_)) => Err(WorkerExecutorError::runtime(
                "Cannot install an entity invocation scope in the primary Store",
            )),
            (OwnerRuntime::Agent, _, None) => Ok(()),
            (OwnerRuntime::Entity(_), Some(_), Some(_)) => Err(WorkerExecutorError::runtime(
                "Entity invocation scope is already installed",
            )),
            (OwnerRuntime::Entity(_), None, None) => Err(WorkerExecutorError::runtime(
                "Entity invocation scope is not installed",
            )),
            _ => {
                if let Some(scope) = &scope {
                    let context = if let Some(started) = scope.span_started() {
                        let span = InvocationContextSpan::local()
                            .with_span_id(started.span_id.clone())
                            .with_start(started.started_at)
                            .parent(started.parent_span_id.as_ref().map(|span_id| {
                                InvocationContextSpan::external_parent(span_id.clone())
                            }))
                            .with_attributes(started.attributes.0.clone())
                            .build();
                        let stack = InvocationContextStack::new(
                            started.trace_id.clone(),
                            span,
                            started.trace_states.clone(),
                        )
                        .limit_depth(self.state.config.limits.max_invocation_context_stack_depth);
                        Some(
                            InvocationContext::from_stack(stack)
                                .map_err(WorkerExecutorError::runtime)?,
                        )
                    } else {
                        None
                    };
                    self.state
                        .set_current_idempotency_key(*scope.idempotency_key());
                    if let Some((context, current_span_id)) = context {
                        let state = self.state.loop_invocation_state_mut();
                        state.invocation_context.switch_to(context);
                        state.current_span_id = current_span_id;
                    }
                    self.state.entity_logical_key_position =
                        scope.logical_key_positions().then_some(OplogIndex::INITIAL);
                } else {
                    self.set_invocation_caller(None);
                    self.state.clear_current_idempotency_key();
                    self.state.entity_logical_key_position = None;
                }
                self.state.inherited_invocation_scope = scope
                    .as_ref()
                    .and_then(EntityInvocationScope::invocation_scope_card)
                    .cloned()
                    .map(InheritedInvocationScope::unchecked);
                if let Some(scope) = &scope {
                    let roots = scope
                        .invocation_scope_card()
                        .map(|card| card.root_card_ids.as_slice())
                        .unwrap_or_default();
                    let interest = self
                        .state
                        .owner_wallet
                        .interest
                        .contribute(Some(scope.invocation_id().clone()), roots);
                    self.state.authority_mut().replace_scope_interest(interest);
                }
                // Clearing execution state precedes retained Store settlement. The retained
                // Store keeps its roots registered until settlement or actual invalidation.
                // A changed scope is not represented by a worker-status generation. Force the next
                // live authorization through the synchronized path, which checks inherited roots.
                self.state.authority_mut().invalidate();
                self.rederive_agent_effective_surface_from_wallet();
                self.entity_invocation_scope = scope;
                if let Some(EntityCallIdentity {
                    caller,
                    middleware_wrapped_tool,
                }) = identity
                {
                    self.set_invocation_caller(Some(caller));
                    self.state
                        .loop_invocation_state_mut()
                        .middleware_wrapped_tool = middleware_wrapped_tool.map(Box::new);
                }
                Ok(())
            }
        }
    }

    pub fn entity_invocation_scope(&self) -> Option<&EntityInvocationScope> {
        self.entity_invocation_scope.as_ref()
    }

    pub(crate) fn set_entity_tool_operation(
        &mut self,
        operation: tool::operation::OwnerToolOperation,
    ) -> Result<(), WorkerExecutorError> {
        if !matches!(
            self.runtime,
            OwnerRuntime::Entity(AgentEntity::Tool(_) | AgentEntity::ToolMiddleware(_))
        ) {
            return Err(WorkerExecutorError::runtime(
                "Tool operation can only be installed in a tool entity Store",
            ));
        }
        if self.entity_tool_operation.replace(operation).is_some() {
            return Err(WorkerExecutorError::runtime(
                "Tool operation is already installed in the entity Store",
            ));
        }
        Ok(())
    }

    pub(crate) fn entity_tool_operation(&self) -> Option<tool::operation::OwnerToolOperation> {
        self.entity_tool_operation.clone()
    }

    /// Installs the caller of the export call the invocation loop runs, and keeps it for the tasks
    /// of the invocation that outlive it (see [`outgoing_caller::InvocationCallers`]). Removing it
    /// also removes the tool that a running middleware layer wraps and the call-tree ancestry.
    pub(crate) fn set_invocation_caller(&mut self, caller: Option<Caller>) {
        if let Some(caller) = &caller {
            let state = &mut self.state;
            let key = state.invocations.loop_key();
            if state.invocations.is_open(key) {
                // One snapshot of the invocations with a live task group serves every kept
                // caller, so the check does not scan the task groups once per caller.
                let running = state.attribution.task_group_keys();
                let invocations = &state.invocations;
                state.invocation_callers.keep(key, caller, |kept| {
                    invocations.is_open(kept) || running.contains(&kept)
                });
            }
        }
        self.state.loop_invocation_state_mut().set_caller(caller);
    }

    /// Installs the call-tree ancestry of the running export call. It goes with the caller:
    /// clearing the caller clears it, so agent-level work never inherits an invocation's map.
    pub(crate) fn set_invocation_ancestors(&mut self, ancestors: InvocationAncestors) {
        self.state.loop_invocation_state_mut().ancestors = ancestors;
    }

    /// Removes the caller of the invocation `key` when the loop ends its call, together with the
    /// tool that a middleware layer wraps. It changes only that invocation's own state: when the
    /// invocation settled earlier and another invocation runs now, the newer invocation keeps
    /// its caller.
    pub(crate) fn clear_invocation_caller(&mut self, key: attribution::InvocationKey) {
        if let Some(state) = self.state.invocations.own_mut(Some(key)) {
            state.set_caller(None);
        }
    }

    /// The ancestry that an outgoing call of the invocation this host call is attributed to
    /// carries to its target. A tool body's call carries what its owner invocation's calls
    /// carry: the owner invocation's ancestry with the owner and that invocation added.
    pub(crate) fn outgoing_ancestors(&self) -> InvocationAncestors {
        match &self.entity_invocation_scope {
            Some(scope) => scope.outgoing_ancestors().clone(),
            None => self
                .state
                .invocation_state()
                .outgoing_ancestors(*self.agent_id()),
        }
    }

    /// The parent that an outgoing call of the code of this Store gives the invocation it
    /// requests: the invocation whose numbering the call's `Start` takes
    /// ([`Self::numbering_root`]). That is a closed invocation whose task still runs, or the
    /// invocation that [`Self::current_invocation_id`] gives; or the agent's own work when no
    /// invocation ID applies, as in a snapshot save or load. A tool body gives the parent that
    /// the calling Store gave when the tool invocation started.
    pub(crate) fn outgoing_parent_invocation(&self) -> ParentInvocation {
        if let Some(parent) = self
            .entity_invocation_scope
            .as_ref()
            .and_then(|scope| scope.outgoing_parent_invocation())
        {
            return parent.clone();
        }
        let attributed = self.attribution.resolve();
        if self.entity_parent_start_index().is_none()
            && self
                .state
                .invocations
                .closed_numbering(attributed)
                .is_some()
            && let Some(closed) = attributed
                .and_then(|key| key.invocation_id())
                .and_then(|id| self.public_state.worker().public_invocation_id(id).ok())
        {
            return ParentInvocation::Invocation(closed);
        }
        match self.current_invocation_id() {
            Some(invocation_id) => ParentInvocation::Invocation(invocation_id),
            None => ParentInvocation::AgentWork(*self.agent_id()),
        }
    }

    /// Installs the ID of the invocation the loop runs, or removes it when `running` is false.
    pub(crate) fn set_invocation_id(&mut self, running: bool) -> Result<(), WorkerExecutorError> {
        let invocation_id = running
            .then(|| self.state.invocations.loop_key().invocation_id())
            .flatten()
            .map(|key| self.public_state.worker().public_invocation_id(key))
            .transpose()?;
        self.state.loop_invocation_state_mut().invocation_id = invocation_id;
        Ok(())
    }

    /// The invocation that the invocation loop runs, or last ran, in this Store. The loop arms
    /// each export call with it.
    pub(crate) fn invocation_key(&self) -> attribution::InvocationKey {
        self.state.invocations.loop_key()
    }

    /// The invocation that the running host code is attributed to; see [`attribution`].
    pub(crate) fn attributed_invocation(&self) -> Option<attribution::InvocationKey> {
        self.attribution.resolve()
    }

    /// The ID of the agent invocation that runs the guest code of this Store. An entity Store
    /// answers with the invocation that encloses its entity invocation.
    pub(crate) fn current_invocation_id(&self) -> Option<golem_common::model::OwnedInvocationId> {
        match &self.entity_invocation_scope {
            Some(scope) => scope.enclosing_invocation_id().cloned(),
            None => self.state.invocation_state().invocation_id.clone(),
        }
    }

    /// The caller of the running code (see [`outgoing_caller::running_code_caller`]): the caller
    /// of its open invocation, the caller of the settled invocation that started its task, or the
    /// agent itself in both roles for code that no invocation started. It never answers with the
    /// caller of another invocation that runs at the same time.
    ///
    /// The executor installs the caller of every invocation before the invocation's code runs, so
    /// an open invocation without a caller is an executor error, never the agent itself.
    pub(crate) fn invocation_caller(&self) -> anyhow::Result<Caller> {
        outgoing_caller::running_code_caller(
            &self.state.invocations,
            &self.state.invocation_callers,
            self.state.attribution.resolve(),
            || self.self_principal(),
        )
        .map_err(outgoing_caller::MissingCaller::into_host_error)
    }

    /// The caller that this Store holds for the invocation that its loop runs, as the executor
    /// installed it. Tests read it at the Store's cleanup boundary.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn installed_invocation_caller(&self) -> Option<Caller> {
        let invocations = &self.state.invocations;
        invocations.get(Some(invocations.loop_key())).caller.clone()
    }

    /// This agent as a principal.
    pub(crate) fn self_principal(&self) -> Principal {
        self.public_state
            .worker()
            .self_principal(self.state.config.resolved_golem_issuer())
    }

    /// The caller that a call made now by the code of this Store gets: an agent call, a create,
    /// a schedule, a fork or a tool call. Compute it when the call is made, never inside a task
    /// that the call spawns, so that every retry of the call carries the same caller.
    pub(crate) fn outgoing_caller(&self) -> anyhow::Result<Caller> {
        Ok(outgoing_caller::outgoing_caller(
            &self.invocation_caller()?,
            &self.calling_code(),
        ))
    }

    /// How the code of this Store appears to what it calls: the agent in its own Store, the tool
    /// in a tool body, the wrapped tool in a middleware layer, and the shell rule for the
    /// built-in shell.
    fn calling_code(&self) -> outgoing_caller::CallingCode {
        use golem_common::model::entity::{AgentEntity, EntityActivationPolicy};
        use outgoing_caller::CallingCode;

        let tool = match &self.runtime {
            OwnerRuntime::Agent => None,
            OwnerRuntime::Entity(AgentEntity::Tool(tool_name)) => {
                match self
                    .entity_invocation_scope
                    .as_ref()
                    .map(|scope| scope.activation().policy())
                {
                    Some(EntityActivationPolicy::Tool { binding, .. }) => {
                        Some((binding.tool_name.clone(), binding.shell))
                    }
                    _ => Some((tool_name.clone(), false)),
                }
            }
            OwnerRuntime::Entity(AgentEntity::ToolMiddleware(_)) => self
                .state
                .invocation_state()
                .middleware_wrapped_tool
                .as_ref()
                .map(|binding| (binding.tool_name.clone(), binding.shell)),
        };
        match tool {
            None => CallingCode::Agent(self.self_principal()),
            Some((_, true)) => {
                let standalone = self
                    .public_state
                    .worker()
                    .get_initial_worker_metadata()
                    .owner_kind
                    == golem_common::model::agent::OwnerKind::StandaloneTool;
                CallingCode::Shell {
                    host: (!standalone).then(|| self.self_principal()),
                }
            }
            Some((tool_name, false)) => {
                CallingCode::Tool(golem_common::model::caller::ToolPrincipal {
                    issuer: self.state.config.resolved_golem_issuer().to_string(),
                    environment_id: self.state.owned_agent_id.environment_id,
                    tool_name,
                })
            }
        }
    }

    pub(crate) fn set_entity_cancellation(
        &mut self,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Result<(), WorkerExecutorError> {
        if !matches!(self.runtime, OwnerRuntime::Entity(_)) {
            return Err(WorkerExecutorError::runtime(
                "Cannot install entity cancellation in the primary Store",
            ));
        }
        if self.entity_cancellation.is_some() {
            return Err(WorkerExecutorError::runtime(
                "Entity cancellation is already installed",
            ));
        }
        self.entity_cancellation = Some(cancellation);
        Ok(())
    }

    pub(in crate::durable_host) fn entity_cancellation(
        &self,
    ) -> Option<tokio_util::sync::CancellationToken> {
        if ENTITY_CANCELLATION_MASKED.try_with(|()| ()).is_ok() {
            None
        } else {
            self.entity_cancellation.clone()
        }
    }

    /// The index of the record that numbers the guest calls of the current invocation: the entity
    /// invocation `Start` of an entity Store, or the `AgentInvocationStarted` of the primary Store.
    pub(crate) fn invocation_anchor(&self) -> Option<OplogIndex> {
        self.entity_parent_start_index().or(self
            .state
            .invocation_state()
            .start_index
            .filter(|index| *index != OplogIndex::NONE))
    }

    /// The anchor that numbers the guest calls of the running code, with the ordinals they take:
    /// the invocation anchor and the invocation's ordinals. Work of an invocation that closed
    /// still belongs to that invocation, so in the primary Store it continues the closed
    /// invocation's numbering, not the numbering of whichever invocation the loop runs at the
    /// call, which replay does not reproduce.
    pub(crate) fn numbering_root(&self) -> Option<(OplogIndex, durability::ImportOrdinals)> {
        if self.entity_parent_start_index().is_none()
            && let Some((anchor, ordinals)) = self
                .state
                .invocations
                .closed_numbering(self.attribution.resolve())
        {
            return Some((anchor, ordinals.clone()));
        }
        self.invocation_anchor()
            .map(|root| (root, self.state.invocation_state().import_ordinals.clone()))
    }

    /// The anchor of [`Self::numbering_root`]: the invocation that the guest calls of the running
    /// code record and that replay reads them under.
    pub(crate) fn numbering_anchor(&self) -> Option<OplogIndex> {
        self.numbering_root().map(|(anchor, _)| anchor)
    }

    /// The observation of a guest read of a durable stream that this Store makes: the entity body
    /// that encloses it, or, in the primary Store, the agent invocation that makes it.
    pub fn guest_stream_observation(
        &self,
    ) -> golem_common::model::durable_stream::StreamConsumerObservation {
        golem_common::model::durable_stream::StreamConsumerObservation::Guest {
            parent_start_index: self.entity_parent_start_index(),
            invocation: self.primary_invocation_anchor(),
        }
    }

    /// The `AgentInvocationStarted` of the agent invocation that code of this Store with no
    /// enclosing entity `Start` belongs to: its [`Self::numbering_anchor`], so work of an
    /// invocation that closed names that invocation, not the invocation the loop runs. A guest
    /// read and a log line record it next to [`Self::entity_parent_start_index`].
    fn primary_invocation_anchor(&self) -> Option<OplogIndex> {
        self.entity_parent_start_index()
            .is_none()
            .then(|| self.numbering_anchor())
            .flatten()
    }

    /// The writer anchor that a log line of this Store records next to
    /// [`Self::entity_parent_start_index`]: the [`Self::primary_invocation_anchor`] of code that
    /// runs with an invocation ID, or of work of a closed invocation, which keeps that
    /// invocation's numbering ([`Self::numbering_root`]) whichever entry the loop focuses. Other
    /// code, such as a snapshot hook or agent-level work, records none, although its entry keeps
    /// the start index of the invocation before it.
    pub(crate) fn log_invocation_anchor(&self) -> Option<OplogIndex> {
        let closed_writer = self
            .state
            .invocations
            .closed_numbering(self.attribution.resolve())
            .is_some();
        (closed_writer || self.current_invocation_id().is_some())
            .then(|| self.primary_invocation_anchor())
            .flatten()
    }

    pub(in crate::durable_host) fn guest_read_order(&self) -> Option<replay_state::GuestReadOrder> {
        self.numbering_anchor()
            .map(|anchor| replay_state::GuestReadOrder { anchor })
    }

    /// How the guest import call that starts next is numbered, decided by the Store's call hook
    /// from the calling guest task's custom invocation scope (see
    /// [`durability::GuestImportNumbering`]).
    pub(crate) fn guest_import_numbering(
        &self,
        custom_invocation_scope: Option<durability::CustomInvocationScope>,
    ) -> durability::ImportNumbering {
        if self.state.snapshotting_mode {
            return durability::ImportNumbering::Unidentified(
                durability::UnidentifiedReason::Snapshotting,
            );
        }
        match self.numbering_root() {
            Some((root, ordinals)) => durability::ImportNumbering::Under {
                root,
                anchor: custom_invocation_scope.map_or(root, |scope| scope.owner_start_index),
                ordinals,
            },
            None => durability::ImportNumbering::Unidentified(
                durability::UnidentifiedReason::OutsideInvocation,
            ),
        }
    }

    /// The invocation id of a direct Store-holding durable call: the id of the guest import that
    /// makes it (see [`durability::GuestImportNumbering::store_holding_call_identity`]). A call
    /// observed by a custom durable invocation records none.
    pub(crate) fn direct_call_invocation_id(
        &mut self,
    ) -> Result<Option<DurableInvocationId>, WorkerExecutorError> {
        if self.state.snapshotting_mode {
            return Ok(None);
        }
        let observed_by_custom_invocation =
            wasmtime::component::current_guest_task_context::<durability::GuestTaskContext>()
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                .as_deref()
                .and_then(durability::GuestTaskContext::current)
                .is_some();
        if observed_by_custom_invocation {
            return Ok(None);
        }
        let Some((root, ordinals)) = self.numbering_root() else {
            return Ok(None);
        };
        Ok(self
            .guest_imports
            .store_holding_call_identity(root, &ordinals)?
            .invocation_id())
    }

    pub(in crate::durable_host) fn entity_parent_start_index(&self) -> Option<OplogIndex> {
        self.entity_invocation_scope
            .as_ref()
            .map(|scope| scope.invocation_id().start_index())
    }

    pub(crate) fn owner_invocation_id(&self) -> Result<OwnerInvocationId, WorkerExecutorError> {
        match &self.runtime {
            OwnerRuntime::Entity(_) => self
                .entity_invocation_scope
                .as_ref()
                .map(|scope| OwnerInvocationId::Entity(scope.invocation_id().clone()))
                .ok_or_else(|| {
                    WorkerExecutorError::runtime(
                        "Entity Store has no active entity invocation scope",
                    )
                }),
            OwnerRuntime::Agent => self
                .state
                .invocation_state()
                .start_index
                .filter(|index| *index != OplogIndex::NONE)
                .map(OwnerInvocationId::Agent)
                .ok_or_else(|| {
                    WorkerExecutorError::runtime("Primary Store has no active invocation Start")
                }),
        }
    }

    pub(crate) async fn enter_primary_invocation_body(
        &self,
    ) -> Result<Option<PrimaryInvocationBody>, WorkerExecutorError> {
        if self.runtime != OwnerRuntime::Agent {
            return Ok(None);
        }
        let start_index = if self.state.snapshotting_mode {
            self.state.oplog.current_oplog_index().await
        } else {
            self.state
                .invocation_state()
                .start_index
                .filter(|index| *index != OplogIndex::NONE)
                .ok_or_else(|| {
                    WorkerExecutorError::runtime("Primary Store has no active invocation Start")
                })?
        };
        let registration = self
            .owner_execution
            .lane()
            .enter_primary(start_index)
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        Ok(Some(PrimaryInvocationBody { registration }))
    }
}
