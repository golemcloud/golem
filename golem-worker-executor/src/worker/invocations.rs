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

//! The invocations of one agent, read from its status record, its persisted result index and its
//! oplog. Nothing here is stored besides the per-invocation entries that the status fold keeps.

use crate::worker::*;
use golem_common::base_model::InvocationCreationRecord;
use golem_common::model::caller::{ClaimVisibility, PublicCaller};
use golem_common::model::oplog::OplogErrorKind;
use golem_common::model::{
    AgentStatus, AgentStatusRecord, InvocationEnd, InvocationId, InvocationOperation,
    InvocationRequestKey, InvocationResultPosition, OplogIndex, PendingInvocationRef,
    RunningInvocation, RunningPhase, Timestamp,
};
use std::collections::HashMap;

/// The lifecycle state of an invocation, as `get` and `list` show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvocationState {
    Pending,
    Scheduled,
    Running,
    /// The running invocation of a suspended agent.
    Waiting,
    Retrying,
    Interrupted,
    Completed,
    /// The invocation recorded its result, then the agent gave up during its background work.
    BackgroundFailed,
    Failed,
    Cancelled,
}

pub enum ObservedInvocationResult {
    /// The agent no longer has the invocation: a revert removed it during the wait.
    NotFound,
    Invocation(AgentInvocationOutput),
    Session {
        value: crate::durable_host::durable_session::SessionValue,
        component_revision: Option<golem_common::model::component::ComponentRevision>,
        target: golem_common::model::durable_stream::PersistedInvocationTarget,
    },
}

/// One invocation of an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationListEntry {
    pub key: InvocationId,
    /// The accepted request entry, when the status fold saw it.
    pub request_index: Option<OplogIndex>,
    active_request: Option<Arc<golem_common::model::agent::InvocationPayloadRef>>,
    /// `None` when its request entry is not known: the fold that found its result did not see
    /// the request.
    pub operation: Option<InvocationOperation>,
    pub state: InvocationState,
    /// In milliseconds, the precision the oplog stores, so a live agent and one read back from
    /// its oplog give the same entry.
    pub accepted_at: Option<Timestamp>,
    /// The timestamp of the last change of its state, in milliseconds. Entry timestamps come
    /// from the clock of the executor that wrote them, so they can go backwards when an agent
    /// moves.
    pub changed_at: Timestamp,
    /// The oplog index of the last change of its state. Inside one agent this is the order of
    /// the changes.
    pub last_change: OplogIndex,
    /// Whether a recorded cancel request is in effect: from the request until the invocation
    /// and its background work end. A request is a flag, never a state.
    pub cancel_requested: bool,
    /// The creation record of the acceptance, when it has one. Only its supplier decodes it.
    pub creation_record: Option<InvocationCreationRecord>,
}

impl InvocationListEntry {
    /// The entry of an invocation with a result. A retry marker only proves exhausted retries
    /// when the status includes it and the invocation no longer runs.
    fn of_result(
        key: InvocationId,
        position: InvocationResultPosition,
        status: &AgentStatusRecord,
    ) -> Self {
        Self {
            key,
            request_index: position.request,
            active_request: position
                .request
                .and_then(|index| status.history.requests.get(&index).cloned()),
            state: match position.end {
                InvocationEnd::Completed => InvocationState::Completed,
                InvocationEnd::Retrying if position.terminal > status.oplog_idx => {
                    InvocationState::Retrying
                }
                InvocationEnd::Failed | InvocationEnd::Retrying => InvocationState::Failed,
                InvocationEnd::Withdrawn | InvocationEnd::Cancelled => InvocationState::Cancelled,
                InvocationEnd::BackgroundFailed { .. } => InvocationState::BackgroundFailed,
            },
            last_change: position.last_change(),
            operation: position.operation,
            accepted_at: position.accepted_at.map(Timestamp::rounded),
            changed_at: position.changed_at.rounded(),
            cancel_requested: false,
            creation_record: position.creation_record,
        }
    }

    fn of_pending(
        key: InvocationId,
        pending: &PendingInvocationRef,
        now: Timestamp,
        status: &AgentStatusRecord,
    ) -> Self {
        Self {
            key,
            request_index: Some(pending.oplog_index),
            active_request: status.history.requests.get(&pending.oplog_index).cloned(),
            operation: pending.operation.clone(),
            // A scheduled invocation becomes pending at its deadline without an entry, so this
            // changes neither its order nor its `changed_at`.
            state: if pending.is_due(now) {
                InvocationState::Pending
            } else {
                InvocationState::Scheduled
            },
            accepted_at: Some(pending.timestamp.rounded()),
            changed_at: pending.timestamp.rounded(),
            last_change: pending.oplog_index,
            cancel_requested: false,
            creation_record: pending.creation_record.clone(),
        }
    }

    /// The entry of the running invocation, with the same rules as the result lookup: a retry
    /// marker of the running invocation is not its result while the agent can still retry it.
    fn of_running(status: &AgentStatusRecord, running: &RunningInvocation) -> Option<Self> {
        let RunningPhase::Executing {
            last_change,
            last_change_at,
            ..
        } = running.phase()
        else {
            return None;
        };
        let state = match status.status {
            _ if runs_no_more(status) => InvocationState::Failed,
            AgentStatus::Interrupted => InvocationState::Interrupted,
            AgentStatus::Suspended => InvocationState::Waiting,
            AgentStatus::Retrying => InvocationState::Retrying,
            _ => InvocationState::Running,
        };
        Some(Self {
            key: *running.key(),
            request_index: Some(running.request().index),
            active_request: status
                .history
                .requests
                .get(&running.request().index)
                .cloned(),
            operation: running.request().operation.clone(),
            state,
            accepted_at: Some(running.request().accepted_at.rounded()),
            changed_at: last_change_at.rounded(),
            last_change: *last_change,
            cancel_requested: false,
            creation_record: running.request().creation_record.clone(),
        })
    }
}

/// Whether the agent exited or failed for good: it runs no more code, so its running invocation
/// has failed and a cancel request of it would reach nothing. A failure during recovery is not
/// final.
pub fn runs_no_more(status: &AgentStatusRecord) -> bool {
    match status.status {
        AgentStatus::Failed => status.last_error_kind != Some(OplogErrorKind::Recovery),
        AgentStatus::Exited => true,
        _ => false,
    }
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    /// Checks the persisted starter, not the holder of an invocation ID. The immediate principals
    /// are compared by their pairs; an agent's pair names the starter's incarnation. Every user
    /// of a tool shares the tool's principal, so for a tool starter the original principals must
    /// also be equal: one user's tool run never reaches an invocation that another user's run
    /// started. An anonymous original equals no principal, so a tool starter with an anonymous
    /// original is reached only with management permission. The caller comes from the
    /// authenticated calling host; guest input must not supply it.
    pub async fn invocation_was_started_by(
        &self,
        key: &InvocationId,
        caller: &Caller,
    ) -> Result<bool, WorkerExecutorError> {
        self.get_pinned_status().await?;
        let metadata = self.get_initial_worker_metadata();
        if let Some(pin) = metadata.standalone_tool.as_deref() {
            pin.validate_owner(
                metadata.agent_id,
                metadata.environment_id,
                metadata.component_id,
            )
            .map_err(WorkerExecutorError::invalid_request)?;
            return Ok(pin.invocation_id == *key && pin.caller.is_same_starter(caller));
        }
        let payload = self.accepted_invocation_payload(key).await?;
        Ok(matches!(
            payload,
            Some(AgentInvocationPayload::AgentMethod { caller: accepted, .. }
                | AgentInvocationPayload::ExternalTool { caller: accepted, .. })
                if accepted.is_same_starter(caller)
        ))
    }

    /// Waits for an accepted invocation without starting or resuming its owner. Events only
    /// wake the observer: the committed record, not an operational failure notification, decides
    /// the invocation's outcome. Dropping this future releases only its subscription.
    ///
    /// The wait follows the agent across its generations: when the observed generation retires
    /// for an interrupt or a revert, the wait goes on in the generation that replaces it, which
    /// is loaded suspended, as this incarnation, once the retiring one has left the cache.
    ///
    /// While the invocation has not started, the wait is refused with `reentrant-call` when it
    /// would wait for an invocation of the awaiter's call tree `ancestors`, so it would never
    /// end; a started one is awaited whatever the call tree. Each generation marks the wait
    /// before it checks this, so when the invocation starts to wait for that call tree after the
    /// check, the invocation loop refuses the wait. The check runs again when background work of
    /// a settled invocation of that call tree starts a host call. The invocation stays pending
    /// for its other awaiters.
    pub async fn observe_invocation_result(
        self: &Arc<Self>,
        key: &InvocationId,
        ancestors: &golem_common::base_model::InvocationAncestors,
    ) -> Result<Result<ObservedInvocationResult, WorkerExecutorError>, WorkerExecutorError> {
        let mut owner = self.clone();
        let ancestors_here = ancestors
            .on(&self.owned_agent_id.agent_id)
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let reentrant_call = || {
            Err(WorkerExecutorError::reentrant_call(
                &self.owned_agent_id.agent_id,
            ))
        };
        let mut awaiting = owner.await_invocation(*key, ancestors_here.clone());
        let mut subscription = self.events().subscribe();
        let mut ownership_check = tokio::time::interval(INVOCATION_OWNERSHIP_RECHECK_INTERVAL);
        // A streaming invocation prepares its session only when its execution starts, so a
        // queued one has none yet: it is looked up again until it is found.
        let mut session = None;
        // A reroute that ends the wait once the committed result has been read again.
        let mut reroute = None;
        loop {
            let pass = owner.observe_invocation_pass(key, &mut session).await;
            match pass {
                Ok(Some(done)) => return Ok(done),
                Ok(None) => {}
                // A reroute decides over a read that failed because the owner left.
                Err(error) => return Err(reroute.take().unwrap_or(error)),
            }
            // A committed result read above beats a reroute.
            if let Some(error) = reroute.take() {
                return Err(error);
            }
            // Before the check, so that a host call which starts during it is not missed.
            let next_host_call = owner.resident_work().next_host_call(&ancestors_here);
            if owner.await_reenters(key, &ancestors_here).await? {
                return Ok(reentrant_call());
            }

            let stopped = tokio::select! {
                biased;
                _ = owner.tasks.stopped() => true,
                _ = owner.owner_retirement_requested.cancelled() => true,
                () = awaiting.refused() => return Ok(reentrant_call()),
                () = next_host_call => false,
                _ = ownership_check.tick() => {
                    // Only a moved shard ends the wait; an assignment that is not set yet does
                    // not, as in `wait_for_invocation_result`.
                    if let Err(error @ WorkerExecutorError::InvalidShardId { .. }) =
                        owner.shard_service().check_worker(&owner.agent_id())
                    {
                        reroute = Some(error);
                    }
                    false
                }
                result = async {
                    match &session {
                        Some((_, streams)) => streams.wait_persisted_result().await,
                        None => std::future::pending().await,
                    }
                } => {
                    result.map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
                    false
                }
                event = subscription.wait_for(|event| match event {
                    Event::InvocationCompleted { agent_id, idempotency_key, .. }
                        if *agent_id == owner.agent_id() && idempotency_key == key => Some(()),
                    _ => None,
                }) => match event {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => false,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Err(WorkerExecutorError::runtime("Invocation event stream closed"));
                    }
                }
            };
            if stopped {
                if owner.answers_as_deleted().await {
                    return Err(WorkerExecutorError::worker_not_found(owner.agent_id()));
                }
                // An interrupt or a revert retires the generation for good, and the agent goes on
                // in the next one. A lost shard, or tasks stopped without a retirement, end the
                // wait here once the committed result has been read again.
                if owner.owner_retirement_requested.is_cancelled()
                    && !owner.retired_for_lost_shard()
                {
                    // A stream session is bound to the generation that opened it.
                    session = None;
                    owner = owner.successor_generation().await?;
                    awaiting = owner.await_invocation(*key, ancestors_here.clone());
                } else {
                    reroute = Some(owner.retirement_error());
                }
            }
        }
    }

    /// This generation, or the one that replaces it when an interrupt is retiring it. An
    /// interrupt is acknowledged while its generation still drains admitted projections, so a
    /// resume or a new invocation sent right after the acknowledgement finds the retiring
    /// generation cached, and continues on its successor once the retirement removed it.
    pub async fn unretired_generation(self: Arc<Self>) -> Result<Arc<Self>, WorkerExecutorError> {
        if self.owner_retirement_requested.is_cancelled()
            && !self.retired_for_lost_shard()
            && !self.deletion_owns_retirement().await
        {
            self.successor_generation().await
        } else {
            Ok(self)
        }
    }

    /// The generation of this incarnation that replaces this retiring one, loaded suspended once
    /// this one has left the cache. A missing owner or another incarnation is `AgentNotFound`.
    /// A retirement that ends with this generation still cached has failed, and its error, not
    /// a successor, is the answer.
    async fn successor_generation(self: &Arc<Self>) -> Result<Arc<Self>, WorkerExecutorError> {
        let unreplaced =
            || WorkerExecutorError::runtime("Worker ownership retired without a successor");
        loop {
            // A shard lost while the retirement runs sends the caller to the new owner.
            if self.retired_for_lost_shard() {
                return Err(self.retirement_error());
            }
            let next = self
                .deps
                .active_agents()
                .get_existing_with_fingerprint(
                    &self.deps,
                    &self.owned_agent_id,
                    Some(self.initial_worker_metadata.fingerprint),
                )
                .await?;
            if !Arc::ptr_eq(&next, self) {
                return Ok(next);
            }
            drop(next);
            // A retirement whose stop failed keeps its generation cached for good.
            if let WorkerInstance::CleanupFailed(error) = self.instance.lock().await.state() {
                return Err(error.clone());
            }
            // A deletion removes this generation itself when it finishes; one that failed leaves
            // it in place.
            if self.deletion_failed().await {
                return Err(unreplaced());
            }
            if !self.deletion_owns_retirement().await {
                match self.owner_retirement.get() {
                    // An interrupt: its shared stop removes this generation before it ends.
                    Some(retirement) => {
                        if let Some(stop) = retirement.stop.get() {
                            stop.clone().await?;
                            if self.is_current_cached_owner().await
                                && !self.deletion_owns_retirement().await
                            {
                                return Err(unreplaced());
                            }
                        }
                    }
                    // A revert holds the owner cleanup from before it requests the retirement
                    // until it removes this generation, so once the cleanup is free a generation
                    // still cached before removal is one the revert failed to replace.
                    None => {
                        let cleanup = self.owner_cleanup.lock().await;
                        if *cleanup == OwnerCleanupState::PreRemoval
                            && self.is_current_cached_owner().await
                            && !self.deletion_owns_retirement().await
                        {
                            return Err(unreplaced());
                        }
                    }
                }
            }
            // The retirement's stop removes this generation from the cache; poll rather than spin.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// One read of [`Self::observe_invocation_result`]: the committed result of the invocation,
    /// or `None` while it has none. `session` keeps the invocation's stream session once found.
    async fn observe_invocation_pass(
        &self,
        key: &InvocationId,
        session: &mut Option<(
            golem_common::model::durable_stream::StreamSessionPreparedRecord,
            crate::durable_host::durable_session::StreamSession,
        )>,
    ) -> Result<Option<Result<ObservedInvocationResult, WorkerExecutorError>>, WorkerExecutorError>
    {
        self.get_pinned_status().await?;
        if session.is_none() {
            *session = self.native_tool_session(key).await?;
        }
        if let Some((prepared, streams)) = session
            && let Some(value) = streams
                .persisted_result()
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
        {
            return Ok(Some(Ok(ObservedInvocationResult::Session {
                value,
                component_revision: self
                    .get_initial_worker_metadata()
                    .component_id
                    .map(|_| prepared.attempt.invocation.target_component_revision),
                target: prepared.attempt.invocation.target.clone(),
            })));
        }
        // The handle found the invocation before the wait, so a later generation that has none
        // lost it to a revert.
        let Some(entry) = self.get_invocation(key).await? else {
            return Ok(Some(Ok(ObservedInvocationResult::NotFound)));
        };
        match entry.state {
            InvocationState::Completed
            | InvocationState::Failed
            | InvocationState::Cancelled
            | InvocationState::BackgroundFailed => {
                // A session result can commit between the first read and the terminal.
                // It remains observable even if producing its streams subsequently failed.
                if session.is_none() {
                    *session = self.native_tool_session(key).await?;
                }
                if let Some((prepared, streams)) = session
                    && let Some(value) = streams.persisted_result().await.map_err(|error| {
                        error.into_worker_executor_error(WorkerExecutorError::runtime)
                    })?
                {
                    return Ok(Some(Ok(ObservedInvocationResult::Session {
                        value,
                        component_revision: self
                            .get_initial_worker_metadata()
                            .component_id
                            .map(|_| prepared.attempt.invocation.target_component_revision),
                        target: prepared.attempt.invocation.target.clone(),
                    })));
                }
                return match self.try_lookup_invocation_result(key).await? {
                    LookupResult::Complete(result) => {
                        Ok(Some(result.map(ObservedInvocationResult::Invocation)))
                    }
                    _ => Err(WorkerExecutorError::recovery_required(
                        "Invocation terminal has no readable result",
                    )),
                };
            }
            InvocationState::Pending
            | InvocationState::Scheduled
            | InvocationState::Running
            | InvocationState::Waiting
            | InvocationState::Retrying
            | InvocationState::Interrupted => {}
        }
        Ok(None)
    }

    /// One page of the listed invocations of the agent that match `filter`, in the list order,
    /// and the position the next page starts after when more may follow.
    ///
    /// This reads the whole result history of the agent: the recent results of the status and,
    /// once they are not the complete history, the persisted result index. Each call costs
    /// O(history).
    pub async fn list_invocation_page(
        &self,
        filter: &InvocationFilter,
        after: Option<InvocationPagePosition>,
        page_size: usize,
    ) -> Result<(Vec<InvocationListEntry>, Option<InvocationPagePosition>), WorkerExecutorError>
    {
        let entries = self.merged_invocations().await?;
        Ok(page_invocations(entries, filter, after, page_size))
    }

    /// The invocations of the agent, in the list order.
    async fn merged_invocations(&self) -> Result<Vec<InvocationListEntry>, WorkerExecutorError> {
        let status = self.state_actor.try_status().await?;
        let mut results: HashMap<InvocationId, InvocationResultPosition> = HashMap::new();
        if !status.invocation_results.is_exact_complete() {
            for (key, position) in self.older_invocation_results(&status).await? {
                keep_latest(&mut results, key, position);
            }
        }
        for (key, position) in status.invocation_results.iter() {
            keep_latest(&mut results, *key, position.clone());
        }
        crate::metrics::workers::record_invocation_listing(results.len());

        Ok(merge_invocations(
            &status,
            results,
            Timestamp::now_utc(),
            self.standalone_invocation_id(),
        ))
    }

    /// The listed invocation with `key`, or `None` when the agent has none.
    pub async fn get_invocation(
        &self,
        key: &InvocationId,
    ) -> Result<Option<InvocationListEntry>, WorkerExecutorError> {
        let status = self.state_actor.try_status().await?;
        let recent = status.invocation_results.position(key);
        let mut results = HashMap::new();
        if !status.invocation_results.is_exact_complete()
            && status.invocation_results.might_contain(key)
            && recent.is_none_or(|position| position.end == InvocationEnd::Withdrawn)
            && let Some(position) = self
                .resolve_old_invocation_result_index(&status, key)
                .await?
        {
            keep_latest(&mut results, *key, position);
        }
        if let Some(position) = recent {
            keep_latest(&mut results, *key, position.clone());
        }
        Ok(merge_invocations(
            &status,
            results,
            Timestamp::now_utc(),
            self.standalone_invocation_id(),
        )
        .into_iter()
        .find(|entry| entry.key == *key)
        .filter(InvocationListEntry::is_listed))
    }

    /// The caller recorded at the accepted request, without starting the agent.
    pub async fn invocation_caller(
        &self,
        entry: &InvocationListEntry,
        claims: ClaimVisibility,
    ) -> Result<Option<PublicCaller>, WorkerExecutorError> {
        let Some(index) = entry.request_index else {
            return Ok(None);
        };
        let payload = self
            .request_payload(entry.active_request.as_ref(), &entry.key, index)
            .await?;
        let caller = match &payload {
            golem_common::model::AgentInvocationPayload::AgentInitialization { caller, .. }
            | golem_common::model::AgentInvocationPayload::AgentMethod { caller, .. }
            | golem_common::model::AgentInvocationPayload::ExternalTool { caller, .. }
            | golem_common::model::AgentInvocationPayload::LoadSnapshot { caller, .. }
            | golem_common::model::AgentInvocationPayload::SaveSnapshot { caller, .. }
            | golem_common::model::AgentInvocationPayload::ProcessOplogEntries { caller, .. }
            | golem_common::model::AgentInvocationPayload::WebhookDelivery { caller, .. } => {
                Some(caller)
            }
            golem_common::model::AgentInvocationPayload::ManualUpdate { .. } => None,
        };
        Ok(caller.map(|caller| PublicCaller::new(caller, claims)))
    }

    /// The invocations of the agent that `request_key` started, at most one per operation.
    ///
    /// The candidate operations are `operation` when it is set, otherwise the methods of the
    /// agent's current type and every operation of the entries. So a key of a method that a
    /// later revision removed is found from its own entry.
    pub async fn lookup_invocations(
        &self,
        request_key: &InvocationRequestKey,
        operation: Option<&str>,
    ) -> Result<Vec<InvocationListEntry>, WorkerExecutorError> {
        let entries = self.merged_invocations().await?;
        let mut operations: Vec<String> = match operation {
            Some(operation) => vec![operation.to_string()],
            None => {
                let mut operations = self.current_method_names().await?;
                operations.extend(
                    entries
                        .iter()
                        .filter_map(|entry| entry.operation.as_ref()?.name().map(str::to_string)),
                );
                operations
            }
        };
        operations.sort();
        operations.dedup();
        let agent_id = self.agent_id();
        let fingerprint = self.initial_worker_metadata.fingerprint;
        let keys: HashMap<InvocationId, String> = operations
            .into_iter()
            .map(|operation| {
                let key = request_key.finalize(agent_id, fingerprint, &operation).id();
                (key, operation)
            })
            .collect();
        Ok(entries
            .into_iter()
            .filter(|entry| {
                keys.get(&entry.key).is_some_and(|operation| {
                    entry.operation.as_ref().and_then(InvocationOperation::name)
                        == Some(operation.as_str())
                })
            })
            .collect())
    }

    /// The method names of the agent type at the agent's current component revision.
    async fn current_method_names(&self) -> Result<Vec<String>, WorkerExecutorError> {
        let Some(parsed) = self.parsed_agent_id.as_ref() else {
            return Ok(Vec::new());
        };
        let revision = self.state_actor.try_status().await?.component_revision;
        let component = self
            .component_service()
            .get_metadata(self.require_component_id()?, Some(revision))
            .await?;
        Ok(component
            .metadata
            .find_agent_type_by_name_ref(&parsed.agent_type)
            .map(|agent_type| {
                agent_type
                    .methods
                    .iter()
                    .map(|method| method.name.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The results that the recent results of `status` no longer hold, from the persisted result
    /// index once catch-up has completed it. An index that is still incomplete is a transient
    /// error.
    async fn older_invocation_results(
        &self,
        status: &AgentStatusRecord,
    ) -> Result<Vec<(InvocationId, InvocationResultPosition)>, WorkerExecutorError> {
        let worker_service = self.deps.worker_service();
        worker_service
            .catch_up_invocation_result_index(
                &self.owned_agent_id,
                self.agent_mode(),
                self.initial_worker_metadata.fingerprint,
                status,
            )
            .await?;
        match worker_service
            .list_invocation_result_index(
                &self.owned_agent_id,
                self.initial_worker_metadata.fingerprint,
                status,
            )
            .await
        {
            Ok(Some(results)) => Ok(results),
            Ok(None) => Err(super::outcome::invocation_result_index_unavailable(
                &self.agent_id(),
                "the invocation result index is incomplete after catch-up".to_string(),
            )
            .into()),
            Err(error) => Err(super::outcome::invocation_result_index_unavailable(
                &self.agent_id(),
                error,
            )
            .into()),
        }
    }
}

/// The kind of an invocation, from its operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvocationKind {
    Method,
    Constructor,
    Tool,
}

impl InvocationListEntry {
    /// `None` when the request of the invocation is not known.
    pub fn kind(&self) -> Option<InvocationKind> {
        match self.operation.as_ref()? {
            InvocationOperation::Method(_) => Some(InvocationKind::Method),
            InvocationOperation::Constructor => Some(InvocationKind::Constructor),
            InvocationOperation::Tool(_) => Some(InvocationKind::Tool),
            InvocationOperation::Internal => None,
        }
    }

    /// Whether `list` shows the entry: internal operations are not listed. An entry whose
    /// operation is not known is listed.
    fn is_listed(&self) -> bool {
        self.operation
            .as_ref()
            .is_none_or(InvocationOperation::is_listed)
    }

    fn position(&self) -> InvocationPagePosition {
        InvocationPagePosition {
            last_change: self.last_change,
            key: self.key,
        }
    }
}

/// Which invocations `list` returns. Every set field must match.
#[derive(Clone, Debug, Default)]
pub struct InvocationFilter {
    pub operation: Option<String>,
    /// Any of these states; every state when empty.
    pub states: Vec<InvocationState>,
    pub kind: Option<InvocationKind>,
    /// Inclusive bounds on `changed_at`.
    pub since: Option<Timestamp>,
    pub until: Option<Timestamp>,
}

impl InvocationFilter {
    fn matches(&self, entry: &InvocationListEntry) -> bool {
        (self.states.is_empty() || self.states.contains(&entry.state))
            && self.since.is_none_or(|since| entry.changed_at >= since)
            && self.until.is_none_or(|until| entry.changed_at <= until)
            && self.operation.as_deref().is_none_or(|operation| {
                entry.operation.as_ref().and_then(InvocationOperation::name) == Some(operation)
            })
            && self.kind.is_none_or(|kind| entry.kind() == Some(kind))
    }
}

/// The largest page `list` returns.
pub const MAX_INVOCATION_PAGE_SIZE: usize = 1000;

/// The page size of a `list` request that names none.
pub const DEFAULT_INVOCATION_PAGE_SIZE: usize = 100;

/// Where a page of `list` ended: the last listed invocation in the list order. The next page
/// starts after it, so an invocation that changes between pages moves before the cursor and is
/// listed at most once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvocationPagePosition {
    pub last_change: OplogIndex,
    pub key: InvocationId,
}

impl InvocationPagePosition {
    /// Whether `entry` comes after this position in the list order.
    fn precedes(&self, entry: &InvocationListEntry) -> bool {
        (entry.last_change, entry.key.0) < (self.last_change, self.key.0)
    }
}

/// One page of the listed entries of `entries` that match `filter`, and the position the next
/// page starts after when more invocations may follow. `entries` are in the list order.
pub(crate) fn page_invocations(
    entries: Vec<InvocationListEntry>,
    filter: &InvocationFilter,
    after: Option<InvocationPagePosition>,
    page_size: usize,
) -> (Vec<InvocationListEntry>, Option<InvocationPagePosition>) {
    let page_size = match page_size {
        0 => DEFAULT_INVOCATION_PAGE_SIZE,
        page_size => page_size.min(MAX_INVOCATION_PAGE_SIZE),
    };
    let mut page = Vec::with_capacity(page_size.min(entries.len()));
    let mut more = false;
    for entry in entries {
        if after.is_some_and(|after| !after.precedes(&entry))
            || !filter.matches(&entry)
            || !entry.is_listed()
        {
            continue;
        }
        if page.len() == page_size {
            more = true;
            break;
        }
        page.push(entry);
    }
    let next = if more {
        page.last().map(InvocationListEntry::position)
    } else {
        None
    };
    (page, next)
}

/// The invocations of `status` and `results`, the latest change first with the invocation ID as
/// the tie-breaker.
///
/// A result answers for its key, as in the result lookup: a queued duplicate of it is not
/// listed, and a rejection after the start ends the running invocation. A retry marker of the
/// running invocation is the exception while the agent can still retry it.
pub(crate) fn merge_invocations(
    status: &AgentStatusRecord,
    mut results: HashMap<InvocationId, InvocationResultPosition>,
    now: Timestamp,
    standalone_invocation_id: Option<InvocationId>,
) -> Vec<InvocationListEntry> {
    let mut entries: Vec<InvocationListEntry> = Vec::new();
    for running in status.running.executing() {
        if answered(&results, running.key(), status.oplog_idx) {
            continue;
        }
        results.remove(running.key());
        if let Some(entry) = InvocationListEntry::of_running(status, running) {
            entries.push(entry);
        }
    }
    // An indexed result also supersedes a queued duplicate. A retry marker newer than the
    // status describes a retry in progress, not the exhaustion of its retries.
    for pending in &status.pending_invocations {
        if let Some(key) = pending.idempotency_key
            && !results.contains_key(&key)
            && !status.is_executing(&key)
        {
            entries.push(InvocationListEntry::of_pending(key, pending, now, status));
        }
    }
    for (key, position) in results {
        entries.push(InvocationListEntry::of_result(key, position, status));
    }
    // A standalone owner's permanent startup failure can precede the invocation's start.
    // Unlike an ordinary agent, it cannot recover to execute the accepted work later.
    if status.status == AgentStatus::Failed
        && let Some(key) = standalone_invocation_id
        && let Some(failed_at) = status.terminal_failure_at
        && let Some(failure_index) = status.terminal_failure_index
        && let Some(entry) = entries.iter_mut().find(|entry| entry.key == key)
        && matches!(
            entry.state,
            InvocationState::Pending | InvocationState::Scheduled | InvocationState::Running
        )
    {
        entry.state = InvocationState::Failed;
        entry.changed_at = failed_at.rounded();
        entry.last_change = failure_index;
    }
    let agent_runs = !runs_no_more(status);
    for entry in &mut entries {
        entry.cancel_requested =
            agent_runs && status.cancel_requests.contains_key(&entry.key.into());
    }
    entries.sort_by(|left, right| {
        right
            .last_change
            .cmp(&left.last_change)
            .then_with(|| right.key.0.cmp(&left.key.0))
    });
    entries
}

/// Whether the indexed entry supersedes the running state of `key` in this status.
fn answered(
    results: &HashMap<InvocationId, InvocationResultPosition>,
    key: &InvocationId,
    status_index: OplogIndex,
) -> bool {
    results.get(key).is_some_and(|position| {
        position.end != InvocationEnd::Retrying || position.terminal > status_index
    })
}

/// Keeps the position of the latest change of `key`. A withdrawal never replaces a result: a key
/// with a result is withdrawn only as a queued duplicate, which keeps the existing result.
fn keep_latest(
    results: &mut HashMap<InvocationId, InvocationResultPosition>,
    key: InvocationId,
    position: InvocationResultPosition,
) {
    match results.get(&key) {
        Some(known)
            if known.last_change() >= position.last_change()
                || position.end == InvocationEnd::Withdrawn => {}
        _ => {
            results.insert(key, position);
        }
    }
}

#[cfg(test)]
mod tests;
