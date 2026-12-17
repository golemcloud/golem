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

use golem_common::model::caller::Caller;

use golem_common::model::InvocationId;

use crate::worker::*;

use golem_common::base_model::InvocationAncestors;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{IdempotencyKey, ScheduleId, ScheduledAction};

use super::lifecycle::UpdateRefusal;
use super::state_actor::{
    DeliveryAppendOutcome, InvocationAdmission, InvocationAppendOutcome, InvocationObservation,
    ResultGenerations, SendAppendError, SendOutcome, SendRefusal, SendTarget, StoredAppend,
    send_decision,
};
use crate::services::oplog::{OplogReadError, OplogReadSource};
use crate::services::worker::FinishedTargetLookup;
use golem_common::model::agent::{FinishedTarget, FinishedTargetRecord};
use golem_common::model::webhook::WebhookRequest;
use golem_common::schema::{SchemaValue, TypedSchemaValue};

fn invocation_wake_time(deadline: Timestamp) -> Result<jiff::Timestamp, WorkerExecutorError> {
    i64::try_from(deadline.to_millis())
        .ok()
        .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
        .ok_or_else(|| {
            WorkerExecutorError::invalid_request(
                "scheduled invocation deadline is outside the supported timestamp range",
            )
        })
}

fn scheduled_invocation_deadline(
    scheduled_at: jiff::Timestamp,
) -> Result<Timestamp, WorkerExecutorError> {
    // Oplog timestamps persist milliseconds. Round up before validating so the wake cannot
    // precede the requested instant or become unrepresentable after the pending entry commits.
    let nanos = scheduled_at.as_nanosecond().max(0);
    let millis = nanos.div_euclid(1_000_000) as u64 + u64::from(nanos.rem_euclid(1_000_000) != 0);
    let deadline = Timestamp::from(millis);
    invocation_wake_time(deadline)?;
    Ok(deadline)
}

pub enum EnqueueInvocationOutcome {
    /// An invocation with the same key was already admitted.
    Existing,
    Appended {
        stored: StoredAppend,
        read_only_epoch: Option<u64>,
    },
}

/// A send to a webhook or a promise of the owner.
pub enum OwnerSend {
    /// A request accepted for the webhook `webhook_number`. The owner stores it as the pending
    /// delivery invocation `invocation_id`; `caller` is the provenance of the sender.
    WebhookDelivery {
        invocation_id: InvocationId,
        webhook_number: u64,
        request: WebhookRequest,
        caller: Caller,
    },
    /// A value for the promise `number`, checked against the schema of the promise.
    PromiseValue { number: u64, value: SchemaValue },
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    pub async fn reserve_awaited_rpc(
        &self,
        binding: Box<golem_common::model::oplog::AwaitedRpcBinding>,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        let guard = self.lock_non_stopping_worker_owned().await;
        guard
            .ensure_not_deleting()
            .map_err(|_| WorkerExecutorError::invalid_request("Worker is being deleted"))?;
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }
        self.state_actor.reserve_awaited_rpc(binding, guard).await
    }

    pub async fn bind_awaited_rpc(
        &self,
        binding: Box<golem_common::model::oplog::AwaitedRpcBinding>,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        self.state_actor.bind_awaited_rpc(binding).await
    }

    #[tracing::instrument(level = "debug", skip_all, fields(agent_id = %self.owned_agent_id.agent_id, epoch = ?epoch))]
    pub async fn reconcile_dropped_rpcs(
        &self,
        epoch: ShardEpoch,
    ) -> Result<Vec<state_actor::PendingRpcCancellation>, WorkerExecutorError> {
        self.state_actor.reconcile_dropped_rpcs(epoch).await
    }

    #[tracing::instrument(level = "debug", skip_all, fields(agent_id = %self.owned_agent_id.agent_id, cancelled_index = %pending.proof.cancelled_index, disposition = ?disposition))]
    pub async fn acknowledge_dropped_rpc(
        &self,
        pending: state_actor::PendingRpcCancellation,
        disposition: golem_common::model::oplog::DroppedRpcCancelDisposition,
    ) -> Result<(), WorkerExecutorError> {
        self.state_actor
            .acknowledge_dropped_rpc(pending, disposition)
            .await
    }

    /// `None` resolves the binding, if the call has one, from retained history.
    pub fn rpc_cancellation_recorder(
        self: &Arc<Self>,
        expected_binding: Option<OplogIndex>,
    ) -> Arc<crate::durable_host::concurrent::CancellationRecorder> {
        let worker = Arc::downgrade(self);
        crate::durable_host::concurrent::CancellationRecorder::new(move |entry| {
            match worker.upgrade() {
                Some(worker) => {
                    worker
                        .state_actor
                        .enqueue_dropped_rpc(entry, expected_binding, worker.clone())
                }
                None => futures::future::ready(Err(WorkerExecutorError::runtime(
                    "Source cancellation owner is retired",
                )))
                .boxed()
                .shared(),
            }
        })
    }

    pub fn spawn_rpc_cleanup(
        &self,
        cleanup: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.tasks.spawn(cleanup);
    }

    pub async fn begin_invocation_admission(
        &self,
        invocation: &AgentInvocation,
        proof: Option<&golem_common::model::oplog::AwaitedRpcProof>,
        origin: Option<&golem_common::model::durable_stream::StreamInvocationId>,
    ) -> Result<Arc<InvocationAdmission>, WorkerExecutorError> {
        let verified = match proof {
            Some(proof) => Some(
                crate::services::rpc::awaited_rpc::validate_dispatch(&self.deps, proof, origin)
                    .await?,
            ),
            None => None,
        };
        self.state_actor
            .begin_invocation_admission(invocation, verified)
            .await
    }

    pub async fn publish_queued_origin_observer(
        &self,
        admission: Arc<InvocationAdmission>,
        publish: impl FnOnce() -> Result<(), WorkerExecutorError>,
    ) -> Result<(), WorkerExecutorError> {
        let guard = self.lock_non_stopping_worker_owned().await;
        guard.ensure_not_deleting().map_err(|_| {
            WorkerExecutorError::invalid_request("Cannot observe a deleting worker")
        })?;
        self.state_actor
            .validate_invocation_admission(admission)
            .await?;
        publish()
    }

    pub(crate) async fn enqueue_oplog_processor<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        invocation: AgentInvocation,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        let AgentInvocation::ProcessOplogEntries { caller, .. } = &invocation else {
            return Err(WorkerExecutorError::invalid_request(
                "processor admission requires an oplog batch",
            ));
        };
        // A processor that does not exist yet is created by the first batch it receives.
        let worker = deps
            .active_agents()
            .get_or_add_oplog_processor(
                deps,
                owned_agent_id,
                component_id,
                component_revision,
                caller.clone(),
            )
            .await?;
        Self::start_if_needed(worker.clone()).await?;
        worker.invoke(invocation).await?;
        Ok(())
    }

    /// Invocation entry point. Returns `Finished(...)` on read-only cache hit,
    /// otherwise `Pending(subscription)`. `Arc<Self>` is needed to spawn the
    /// detached observer that fills the read-only cache on completion.
    pub async fn invoke(
        self: Arc<Self>,
        invocation: AgentInvocation,
    ) -> Result<ResultOrSubscription, WorkerExecutorError> {
        self.invoke_with_attachment(invocation, None, true, false, None)
            .await
    }

    /// `requires_own_record` admits a new key with its own durable record even when the
    /// read-only cache holds a matching result, so the key can be looked up later. The
    /// invocation keeps its read-only classification.
    async fn invoke_with_attachment(
        self: Arc<Self>,
        invocation: AgentInvocation,
        attachment: Option<StreamSessionAttachedRecord>,
        allow_cache: bool,
        requires_own_record: bool,
        invocation_admission: Option<Arc<InvocationAdmission>>,
    ) -> Result<ResultOrSubscription, WorkerExecutorError> {
        self.ensure_invocation_owner(&invocation)?;
        let invocation_admission = match invocation_admission {
            Some(admission) => admission,
            None => {
                self.state_actor
                    .begin_invocation_admission(&invocation, None)
                    .await?
            }
        };
        if let Some(attachment) = &attachment {
            self.ensure_matching_stream_attachment(attachment).await?;
        }
        let idempotency_key = Self::require_idempotency_key(&invocation)?;

        // Recorded requests take precedence over a newer read-only cache entry.
        let subscription = self.events().subscribe();
        match self.lookup_matching_invocation(&invocation).await? {
            LookupResult::Complete(output) => return Ok(ResultOrSubscription::Finished(output)),
            LookupResult::Pending => return Ok(ResultOrSubscription::Pending(subscription)),
            LookupResult::Interrupted => {
                return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
            }
            LookupResult::New => {}
        }

        // Classification uses the in-memory component snapshot - no metadata
        // fetch on the hot path.
        let read_only_ctx = allow_cache
            .then(|| self.read_only_context_for(&invocation))
            .flatten();

        let effect = if read_only_ctx.is_some() {
            read_only_cache::InvocationEffect::ReadOnly
        } else {
            read_only_cache::InvocationEffect::Mutating
        };

        // Cache HIT: still refuse on deleting / startup-failed worker.
        if let Some(ro) = read_only_ctx.as_ref().filter(|_| !requires_own_record) {
            let no_cache = !ro.cacheable || is_no_cache(&ro.cfg.cache_policy);
            if !no_cache {
                let cur_epoch = self.read_only_cache_epoch.load(Ordering::SeqCst);
                let key = read_only_cache::build_read_only_cache_key(
                    &ro.method_name,
                    &ro.input,
                    &ro.caller,
                    ro.component_revision,
                    cur_epoch,
                );
                if let Some(entry) = self.read_only_cache.try_get(&key).await {
                    if !entry.is_expired(tokio::time::Instant::now()) {
                        let instance_guard = self.lock_non_stopping_worker().await;
                        if instance_guard.ensure_not_deleting().is_err() {
                            return Err(WorkerExecutorError::invalid_request(
                                "Cannot enqueue invocation to a deleting worker",
                            ));
                        }
                        if let Some(err) = instance_guard.startup_failure() {
                            return Err(err.clone());
                        }
                        match self.lookup_matching_invocation(&invocation).await? {
                            LookupResult::Complete(output) => {
                                return Ok(ResultOrSubscription::Finished(output));
                            }
                            LookupResult::Pending => {
                                return Ok(ResultOrSubscription::Pending(subscription));
                            }
                            LookupResult::Interrupted => {
                                return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
                            }
                            LookupResult::New => {}
                        }
                        if self
                            .current_component
                            .load()
                            .as_ref()
                            .is_some_and(|component| component.revision == ro.component_revision)
                            && self.read_only_cache_epoch.load(Ordering::SeqCst) == cur_epoch
                            && !entry.is_expired(tokio::time::Instant::now())
                            && let InvocationObservation::Observed(output) = self
                                .state_actor
                                .observe_invocation(
                                    invocation_admission.clone(),
                                    entry.output.clone(),
                                )
                                .await?
                        {
                            return Ok(ResultOrSubscription::Finished(Ok(*output)));
                        }
                    } else {
                        // Only evict if the stored entry is still ours.
                        let me = entry.clone();
                        let _ = self
                            .read_only_cache
                            .remove_if_cached(&key, move |current| Arc::ptr_eq(current, &me))
                            .await;
                    }
                }
            }
        }

        // Subscribe before enqueue/lookup to avoid missing the completion event.
        let subscription = self.events().subscribe();
        let observer_sub = if let Some(ro) = &read_only_ctx {
            if !ro.cacheable || is_no_cache(&ro.cfg.cache_policy) {
                None
            } else {
                Some(self.events().subscribe())
            }
        } else {
            None
        };

        let watch = read_only_ctx
            .as_ref()
            .map(|_| self.read_only_misses.watch(idempotency_key));
        let output = async { self.lookup_matching_invocation(&invocation).await }
            .instrument(span!(
                Level::INFO,
                "lookup_invocation_result",
                agent_id = %self.owned_agent_id.agent_id,
                idempotency_key = %idempotency_key,
            ))
            .await?;
        let (result, enqueue_epoch) = match output {
            LookupResult::Complete(output) => (ResultOrSubscription::Finished(output), None),
            LookupResult::Interrupted => {
                return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
            }
            LookupResult::Pending => (ResultOrSubscription::Pending(subscription), None),
            LookupResult::New => {
                if let AgentInvocation::AgentMethod {
                    scope_card: Some(scope_card),
                    ..
                } = &invocation
                {
                    crate::services::card::validate_scope_card(
                        self.card_service().as_ref(),
                        scope_card,
                    )
                    .await?;
                }
                // For ReadOnly the helper returns the epoch captured under the
                // enqueue lock; using any other epoch could store stale data.
                let captured = match self
                    .enqueue_worker_invocation_admitted(
                        invocation,
                        effect,
                        None,
                        attachment,
                        Some(invocation_admission.clone()),
                        !requires_own_record,
                    )
                    .await?
                {
                    EnqueueInvocationOutcome::Existing => None,
                    EnqueueInvocationOutcome::Appended {
                        stored: StoredAppend::Reported(_),
                        read_only_epoch,
                    } => read_only_epoch,
                    EnqueueInvocationOutcome::Appended {
                        stored: StoredAppend::Unreported(error),
                        ..
                    } => {
                        return Err(self.resolve_committed_invocation_failure(error).await);
                    }
                };
                (ResultOrSubscription::Pending(subscription), captured)
            }
        };

        // Only populate the cache when this call owns the enqueue (only then
        // do we have a valid epoch).
        if let Some(ro) = read_only_ctx
            && let (Some(mut obs_sub), Some(epoch), Some(watch)) =
                (observer_sub, enqueue_epoch, watch)
        {
            // Do not capture `Arc<Self>` - a never-completing invocation would
            // otherwise pin the worker.
            let cache = self.read_only_cache.clone();
            // The observer task does a final epoch recheck before insert
            // (`populate_read_only_cache`), so it needs the live atomic.
            let read_only_cache_epoch = self.read_only_cache_epoch.clone();
            let agent_id = self.owned_agent_id.agent_id;
            let idem = idempotency_key;
            tokio::spawn(async move {
                let wait_result = obs_sub
                    .wait_for(|event| match event {
                        Event::InvocationCompleted {
                            agent_id: ev_agent,
                            idempotency_key,
                            result,
                        } if *ev_agent == agent_id && *idempotency_key == idem => {
                            Some(result.clone())
                        }
                        _ => None,
                    })
                    .await;
                if let Ok(result) = wait_result
                    && let Ok(output) = *result
                    && matches!(output.result, AgentInvocationResult::AgentMethod { .. })
                    && watch.ran_alone()
                {
                    populate_read_only_cache(&cache, &read_only_cache_epoch, &ro, epoch, output)
                        .await;
                }
            });
        }

        Ok(result)
    }
    /// Admits a native external-tool invocation for this exact owner.
    ///
    /// The caller is trusted to have authenticated the supplied caller and context at its
    /// ingress boundary. This method preserves ordinary invocation queue, idempotency, scope-card,
    /// result, and cache-invalidation semantics; it does not establish a separate permission
    /// boundary.
    pub async fn invoke_external_tool(
        self: Arc<Self>,
        expected_fingerprint: AgentFingerprint,
        idempotency_key: InvocationId,
        tool_name: ToolName,
        command_path: Vec<String>,
        input: TypedSchemaValue,
        invocation_context: InvocationContextStack,
        caller: Caller,
        scope_card: Option<golem_common::model::card::ScopeCard>,
        env_overlay: golem_common::model::entity::EnvOverlay,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        if self.initial_worker_metadata.owner_kind == OwnerKind::OplogProcessor {
            return Err(WorkerExecutorError::invalid_request(
                "external tool invocation is not supported for an oplog processor owner",
            ));
        }
        if self.initial_worker_metadata.fingerprint != expected_fingerprint {
            return Err(WorkerExecutorError::invalid_request(
                "external tool invocation owner fingerprint does not match",
            ));
        }

        let invocation = self
            .prepare_external_tool_invocation(
                idempotency_key,
                tool_name,
                command_path,
                input,
                false,
                false,
                false,
                None,
                false,
                invocation_context,
                caller,
                scope_card,
                env_overlay,
                InvocationAncestors::default(),
            )
            .await?;
        self.invoke_and_await(invocation).await
    }
    pub(crate) async fn prepare_external_tool_invocation(
        &self,
        idempotency_key: InvocationId,
        tool_name: ToolName,
        command_path: Vec<String>,
        input: TypedSchemaValue,
        stdin: bool,
        stdout: bool,
        stderr: bool,
        expected_deployment_revision: Option<DeploymentRevision>,
        refuse_provisioned_files: bool,
        invocation_context: InvocationContextStack,
        caller: Caller,
        scope_card: Option<golem_common::model::card::ScopeCard>,
        env_overlay: golem_common::model::entity::EnvOverlay,
        ancestors: InvocationAncestors,
    ) -> Result<AgentInvocation, WorkerExecutorError> {
        let accepted_index = self
            .durable_stream_session_status(&idempotency_key)
            .await?
            .and_then(|status| status.initial_pending_invocation_oplog_index);
        let accepted_payload = self.accepted_invocation_payload(&idempotency_key).await?;
        let already_accepted = accepted_payload.is_some() || accepted_index.is_some();
        let standalone = self.initial_worker_metadata.standalone_tool.as_ref();
        let activation = if let Some(standalone) = standalone {
            Box::new(standalone.activation.clone())
        } else if let Some(payload) = accepted_payload {
            let AgentInvocationPayload::ExternalTool { activation, .. } = payload else {
                return Err(WorkerExecutorError::invalid_request(
                    "IdempotencyConflict: invocation key is already bound to an agent method",
                ));
            };
            activation
        } else if let Some(index) = accepted_index {
            let OplogEntry::PendingAgentInvocation {
                invocation_id: accepted_key,
                operation,
                payload,
                ..
            } = self.oplog.read(index).await?
            else {
                return Err(WorkerExecutorError::runtime(
                    "native session does not reference a pending invocation",
                ));
            };
            if accepted_key != idempotency_key {
                return Err(WorkerExecutorError::runtime(
                    "native session references a different invocation key",
                ));
            }
            let payload = self
                .oplog
                .download_request_classified(*operation, payload)
                .await
                .map_err(|error| {
                    self.invocation_payload_read_error(
                        "accepted invocation request payload",
                        index,
                        error,
                    )
                })?;
            let AgentInvocationPayload::ExternalTool { activation, .. } = payload else {
                return Err(WorkerExecutorError::invalid_request(
                    "invocation key is already bound to an agent method",
                ));
            };
            activation
        } else {
            // The resident component snapshot starts at the CREATE revision and is only refreshed by
            // instance startup. Admission can happen while the owner is cold, so resolve against the
            // revision folded from the authoritative oplog status instead.
            let component_revision = self.state_actor.status().await.component_revision;
            let component = self
                .component_service()
                .get_metadata(self.require_component_id()?, Some(component_revision))
                .await?;
            let owner = match &self.owner_context {
                ResolvedOwnerContext::StandaloneTool(_) => ToolBindingOwner::Declaration,
                ResolvedOwnerContext::Agent(agent) => ToolBindingOwner::AgentType {
                    agent_type_name: agent.agent_type.clone(),
                },
                ResolvedOwnerContext::OplogProcessor => ToolBindingOwner::ComponentBaseline {
                    component_id: component.id,
                },
            };
            match self
                .environment_state_service()
                .get_tool_activation(
                    self.owned_agent_id.environment_id,
                    component.id,
                    component_revision,
                    &owner,
                    &tool_name,
                )
                .await
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
            {
                crate::services::environment_state::ToolActivationOutcome::Ready(activation) => {
                    activation
                }
                crate::services::environment_state::ToolActivationOutcome::NotBound => {
                    self.require_expected_deployment_of_a_missing_tool(
                        expected_deployment_revision,
                        component.id,
                        component_revision,
                    )
                    .await?;
                    return Err(WorkerExecutorError::permission_denied(format!(
                        "tool '{tool_name}' is not bound to owner '{owner:?}'"
                    )));
                }
                crate::services::environment_state::ToolActivationOutcome::NotRegistered => {
                    self.require_expected_deployment_of_a_missing_tool(
                        expected_deployment_revision,
                        component.id,
                        component_revision,
                    )
                    .await?;
                    return Err(WorkerExecutorError::invalid_request(format!(
                        "tool '{tool_name}' is not registered"
                    )));
                }
            }
        };
        if self.initial_worker_metadata.owner_kind == OwnerKind::StandaloneTool {
            let accepted = self
                .initial_worker_metadata
                .standalone_tool
                .as_ref()
                .ok_or_else(|| WorkerExecutorError::runtime("standalone owner has no identity"))?;
            if accepted.invocation_id != idempotency_key
                || accepted.tool_name != tool_name
                || accepted.command_path != command_path
            {
                return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                    agent_id: self.owned_agent_id.agent_id,
                });
            }
        }
        if !already_accepted {
            require_expected_tool_deployment_revision(
                expected_deployment_revision,
                activation.registered_tool.deployment_revision,
            )?;
            require_no_provisioned_files(refuse_provisioned_files, &activation, &tool_name)?;
            require_canonical_command_path(&activation, &tool_name, &command_path)?;
            if let Some(scope_card) = &scope_card {
                crate::services::card::validate_scope_card(
                    self.card_service().as_ref(),
                    scope_card,
                )
                .await?;
            }
        }
        let invocation = AgentInvocation::ExternalTool {
            idempotency_key,
            tool_name,
            command_path,
            input: Box::new(input),
            stdin,
            stdout,
            stderr,
            activation,
            ancestors,
            invocation_context,
            caller,
            scope_card,
            env_overlay,
        };
        if already_accepted {
            self.ensure_matching_invocation_payload(
                &Self::require_idempotency_key(&invocation)?,
                &invocation.clone().into_parts().1,
                None,
            )
            .await?;
        }
        Ok(invocation)
    }
    /// Refuses with a revision mismatch a request for a tool that the agent's deployment does not
    /// have, when the request names another deployment: that deployment can have the tool.
    async fn require_expected_deployment_of_a_missing_tool(
        &self,
        expected_deployment_revision: Option<DeploymentRevision>,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<(), WorkerExecutorError> {
        let Some(expected) = expected_deployment_revision else {
            return Ok(());
        };
        let deployment = self
            .environment_state_service()
            .get_live_tool_deployment_state(
                self.owned_agent_id.environment_id,
                component_id,
                component_revision,
            )
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        match deployment {
            Some(deployment) => require_expected_tool_deployment_revision(
                Some(expected),
                deployment.deployment_revision,
            ),
            None => Ok(()),
        }
    }

    /// Invokes the worker and awaits for a result.
    ///
    /// For cacheable read-only `AgentMethod` invocations, concurrent Await
    /// misses for the same `ReadOnlyCacheKey` are *coalesced* via
    /// [`golem_service_support::cache::Cache::get_or_insert_simple`] — only the first
    /// caller runs the underlying invocation and populates the cache; later
    /// concurrent callers receive the same result without re-enqueueing.
    ///
    /// Coalescing is intentionally scoped to the Await path. Fire-and-forget
    /// (`invoke`) callers must return immediately, so they do not block on
    /// pending entries and continue to use the detached observer to populate
    /// the cache. The unified key shape means an Await coalesce and a
    /// fire-and-forget observer can race; both produce the same
    /// [`ReadOnlyCacheEntry`] from the same output, so the race is benign.
    pub async fn invoke_and_await(
        self: Arc<Self>,
        invocation: AgentInvocation,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        self.invoke_and_await_with_notifier(invocation, None).await
    }
    pub(crate) async fn invoke_and_await_with_notifier(
        self: Arc<Self>,
        invocation: AgentInvocation,
        admission: Option<tokio::sync::oneshot::Sender<read_only_cache::AdmissionSignal>>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        self.invoke_and_await_with_attachment(invocation, admission, None)
            .await
    }

    pub(crate) async fn invoke_and_await_with_attachment(
        self: Arc<Self>,
        invocation: AgentInvocation,
        admission: Option<tokio::sync::oneshot::Sender<read_only_cache::AdmissionSignal>>,
        attachment: Option<StreamSessionAttachedRecord>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        self.invoke_and_await_admitted(invocation, admission, attachment, None)
            .await
    }

    pub async fn invoke_and_await_admitted(
        self: Arc<Self>,
        invocation: AgentInvocation,
        mut admission: Option<tokio::sync::oneshot::Sender<read_only_cache::AdmissionSignal>>,
        attachment: Option<StreamSessionAttachedRecord>,
        invocation_admission: Option<Arc<InvocationAdmission>>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        self.ensure_invocation_owner(&invocation)?;
        let invocation_admission = match invocation_admission {
            Some(admission) => admission,
            None => {
                self.state_actor
                    .begin_invocation_admission(&invocation, None)
                    .await?
            }
        };
        let id = Self::require_idempotency_key(&invocation)?;
        let status = self.get_repaired_status().await?;
        if let Some(observed_at) = status
            .awaited_rpc
            .reservations
            .get(&id)
            .and_then(|reservation| reservation.observation)
            && let output =
                crate::services::rpc::awaited_rpc::read_observation(&*self.oplog, observed_at)
                    .await?
            && let InvocationObservation::Observed(output) = self
                .state_actor
                .observe_invocation(invocation_admission.clone(), *output)
                .await?
        {
            if let Some(admission) = admission {
                let _ = admission.send(read_only_cache::AdmissionSignal::Immediate);
            }
            return Ok(*output);
        }
        drop(status);
        if let Some(attachment) = &attachment {
            self.ensure_matching_stream_attachment(attachment).await?;
        }
        let idempotency_key = Self::require_idempotency_key(&invocation)?;

        // Fast path: read-only Await coalescing.
        //
        // Coalescing is only safe for genuinely new invocations.
        // Idempotency replay (`lookup_invocation_result` returns `Complete`)
        // must return the result that was recorded under whatever epoch the
        // original invocation ran in — so coalescing the call (and caching
        // its result under the current epoch's `ReadOnlyCacheKey`) would
        // poison the cache. `Pending` means another caller is responsible
        // for completing the invocation, so we just await the existing
        // result instead of enqueueing a duplicate or caching here.
        //
        // Handle existing identities before consulting the current cache epoch.
        let lookup_for_coalesce = if let Some(ro) = self.read_only_context_for(&invocation)
            && ro.cacheable
            && !is_no_cache(&ro.cfg.cache_policy)
        {
            Some((
                ro,
                async { self.lookup_matching_invocation(&invocation).await }
                    .instrument(span!(
                        Level::INFO,
                        "lookup_invocation_result",
                        agent_id = %self.owned_agent_id.agent_id,
                        idempotency_key = %idempotency_key,
                    ))
                    .await?,
            ))
        } else {
            None
        };

        match lookup_for_coalesce {
            Some((_, LookupResult::Complete(Ok(output)))) => {
                if let Some(tx) = admission.take() {
                    let _ = tx.send(read_only_cache::AdmissionSignal::Immediate);
                }
                return Ok(output);
            }
            Some((_, LookupResult::Complete(Err(err)))) => {
                if let Some(tx) = admission.take() {
                    let _ = tx.send(read_only_cache::AdmissionSignal::Failure(err.clone()));
                }
                return Err(err);
            }
            Some((_, LookupResult::Interrupted)) => {
                return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
            }
            Some((_, LookupResult::Pending)) => {
                // Another caller already enqueued this idempotency key. Wait
                // for its result without going through `Worker::invoke` (so a
                // current-epoch read-only cache HIT cannot shadow the
                // recorded idempotency result), and do not populate the
                // read-only cache here.
                let subscription = self.events().subscribe();
                Worker::start_if_needed(self.clone()).await?;
                if let Some(tx) = admission.take() {
                    let _ = tx.send(read_only_cache::AdmissionSignal::Queued);
                }
                let result = self
                    .wait_for_invocation_result(&idempotency_key, subscription)
                    .await;
                return match result {
                    Ok(LookupResult::Complete(Ok(output))) => Ok(output),
                    Ok(LookupResult::Complete(Err(err))) => Err(err),
                    Ok(LookupResult::Interrupted) => {
                        Err(InterruptKind::Interrupt(Timestamp::now_utc()).into())
                    }
                    Ok(LookupResult::Pending) => Err(WorkerExecutorError::unknown(
                        "Unexpected pending result after invoke",
                    )),
                    Ok(LookupResult::New) => Err(WorkerExecutorError::unknown(
                        "Unexpected missing result after invoke",
                    )),
                    Err(recv_error) => Err(WorkerExecutorError::unknown(format!(
                        "Failed waiting for invocation result: {recv_error}"
                    ))),
                };
            }
            _ => {}
        }

        if let Some((ro, LookupResult::New)) = lookup_for_coalesce {
            'observation: {
                // Use the same key shape as the `invoke` cache HIT path so a hit
                // there and a coalesced miss here see the same entry.
                let cur_epoch = self.read_only_cache_epoch.load(Ordering::SeqCst);
                let key = read_only_cache::build_read_only_cache_key(
                    &ro.method_name,
                    &ro.input,
                    &ro.caller,
                    ro.component_revision,
                    cur_epoch,
                );
                let observation_guard = self.lock_non_stopping_worker().await;
                observation_guard.ensure_not_deleting()?;
                if let Some(error) = observation_guard.startup_failure() {
                    return Err(error.clone());
                }
                if self
                    .current_component
                    .load()
                    .as_ref()
                    .is_none_or(|component| component.revision != ro.component_revision)
                    || self.read_only_cache_epoch.load(Ordering::SeqCst) != cur_epoch
                {
                    break 'observation;
                }

                // Honor TTL up front: a stale entry must miss, not hit (mirrors
                // the `Worker::invoke` HIT path).
                if let Some(entry) = self.read_only_cache.try_get(&key).await {
                    if !entry.is_expired(tokio::time::Instant::now()) {
                        // Apply the same `is_deleting` / `startup_failure` guard
                        // the HIT path in `invoke` applies, so we don't return a
                        // cached value for a worker that's about to disappear.
                        let recorded = self.lookup_matching_invocation(&invocation).await?;
                        match recorded {
                            LookupResult::Complete(result) => {
                                if let Some(tx) = admission.take() {
                                    let signal = match &result {
                                        Ok(_) => read_only_cache::AdmissionSignal::Immediate,
                                        Err(error) => {
                                            read_only_cache::AdmissionSignal::Failure(error.clone())
                                        }
                                    };
                                    let _ = tx.send(signal);
                                }
                                return result;
                            }
                            LookupResult::Pending => {
                                drop(observation_guard);
                                Worker::start_if_needed(self.clone()).await?;
                                if let Some(tx) = admission.take() {
                                    let _ = tx.send(read_only_cache::AdmissionSignal::Queued);
                                }
                                return self.await_enqueued_invocation(idempotency_key).await;
                            }
                            LookupResult::Interrupted => {
                                return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
                            }
                            LookupResult::New => {}
                        }
                        if self
                            .current_component
                            .load()
                            .as_ref()
                            .is_none_or(|component| component.revision != ro.component_revision)
                            || self.read_only_cache_epoch.load(Ordering::SeqCst) != cur_epoch
                            || entry.is_expired(tokio::time::Instant::now())
                        {
                            break 'observation;
                        }
                        let output = match self
                            .state_actor
                            .observe_invocation(invocation_admission.clone(), entry.output.clone())
                            .await?
                        {
                            InvocationObservation::Observed(output) => *output,
                            InvocationObservation::UseOwnInvocation => {
                                drop(observation_guard);
                                return self
                                    .await_matching_own_invocation(&invocation, &mut admission)
                                    .await;
                            }
                        };
                        if let Some(tx) = admission.take() {
                            let _ = tx.send(read_only_cache::AdmissionSignal::Immediate);
                        }
                        return Ok(output);
                    } else {
                        let me = entry.clone();
                        let _ = self
                            .read_only_cache
                            .remove_if_cached(&key, move |current| Arc::ptr_eq(current, &me))
                            .await;
                    }
                }

                // The cache key holds no ancestry, so a pending miss can belong to a caller
                // outside the call tree that has to wait for this tree's invocation on the
                // agent. A caller whose tree lists the agent goes through its own admission,
                // which refuses it with `reentrant-call` when it would wait for its ancestor.
                if invocation.ancestors().lists(&self.owned_agent_id.agent_id) {
                    break 'observation;
                }

                // Coalesce concurrent first-time misses for this key. Only the
                // first caller spawns the underlying invocation; subsequent
                // concurrent callers wait on the same pending entry inside
                // `get_or_insert_simple_spawned` and receive the same
                // `ReadOnlyCacheEntry`.
                //
                // The spawned closure runs `invoke_and_await_uncoalesced` to
                // bypass this coalescing path. Returning Err removes the pending
                // entry so a later caller retries (failures must not poison the
                // cache).
                //
                // The closure is spawned via `tokio::task::spawn` (see
                // [`Cache::get_or_insert_spawned`]) so that cancellation of any
                // single Await caller does NOT leave the pending entry stuck
                // forever — the spawned owner future survives caller drop and
                // resolves the entry one way or the other.
                let ro_for_closure = ro.clone();
                let worker = self.clone();
                let invocation_for_closure = invocation.clone();
                let idem_for_closure = idempotency_key;
                let owner_attachment = attachment.clone();
                let owner_admission = invocation_admission.clone();

                // The owner future is spawned and deliberately survives this caller, so
                // it cannot run inside the caller's span - that would hold the gRPC span
                // open for the whole invocation. It links back instead, so the coalesced
                // execution is still reachable from the request that started it.
                //
                // Captured before the wait span rather than inside it, unlike
                // `enqueue_worker_invocation_with_effect`: N callers coalesce onto one
                // execution, so linking to any one
                // caller's wait would pick an arbitrary winner. The request that owns the
                // execution is the honest originator.
                let origin = TraceOrigin::capture_current();
                let owner_agent_id = self.owned_agent_id.agent_id;
                let owner_idempotency_key = idempotency_key;

                let pending_or_final = async {
                self.read_only_cache
                    .get_or_insert_pending(
                        &key,
                        move || {
                            read_only_cache::PendingReadOnlyCacheEntry::Invocation(
                                read_only_cache::PendingReadOnlyInvocation::new(),
                            )
                        },
                        move |pending| {
                            let read_only_cache::PendingReadOnlyCacheEntry::Invocation(pending) = pending.clone() else {
                                unreachable!("coalesced invocation created an immediate pending entry")
                            };
                        let watch = worker.read_only_misses.watch(idem_for_closure);
                        let span = related_span!(
                            origin,
                            Level::INFO,
                            "read_only_invocation",
                            agent_id = %owner_agent_id,
                            idempotency_key = %owner_idempotency_key,
                        );
                            Box::pin(async move {
                            let output = Worker::invoke_and_await_uncoalesced_admitted(
                                worker,
                                invocation_for_closure,
                                idem_for_closure,
                                Some(pending.clone()),
                                owner_attachment,
                                Some(owner_admission),
                            )
                            .await.inspect_err(|error| {
                                pending.publish(read_only_cache::AdmissionSignal::Failure(error.clone()));
                            })?;
                            if !matches!(output.result, AgentInvocationResult::AgentMethod { .. }) {
                                // Defensive: only `AgentMethod` outputs are cacheable.
                                return Err(WorkerExecutorError::unknown(
                                    "read-only invocation produced a non-AgentMethod result",
                                ));
                            }
                            Ok(build_read_only_cache_entry(&ro_for_closure, output, watch.ran_alone()))
                            }.instrument(span))
                        },
                    )
                    .await
            }
            // The caller's own share: however long it waits for the coalesced
            // execution, whether or not it is the one that owns it.
            .instrument(span!(
                Level::INFO,
                "wait_for_read_only_invocation",
                agent_id = %self.owned_agent_id.agent_id,
                idempotency_key = %idempotency_key,
            ))
            .await;
                let namespace_current = self
                    .current_component
                    .load()
                    .as_ref()
                    .is_some_and(|component| component.revision == ro.component_revision)
                    && self.read_only_cache_epoch.load(Ordering::SeqCst) == cur_epoch;
                drop(observation_guard);
                if !namespace_current {
                    break 'observation;
                }
                let entry_result = match pending_or_final {
                    Ok(entry) => match entry {
                        PendingOrFinal::Final(entry) => {
                            self.ensure_matching_invocation_payload(
                                &idempotency_key,
                                &invocation.clone().into_parts().1,
                                None,
                            )
                            .await?;
                            Ok(entry)
                        }
                        PendingOrFinal::Pending(mut pending) => {
                            let pending_invocation = match &pending.value {
                                read_only_cache::PendingReadOnlyCacheEntry::Immediate => None,
                                read_only_cache::PendingReadOnlyCacheEntry::Invocation(value) => {
                                    Some(value.clone())
                                }
                            };
                            if let Some(value) = &pending_invocation {
                                let _ = value.admission().await;
                            }
                            let own_admission =
                                match self.lookup_matching_invocation(&invocation).await? {
                                    LookupResult::Pending => {
                                        Some(read_only_cache::AdmissionSignal::Queued)
                                    }
                                    LookupResult::Complete(Ok(_)) => {
                                        Some(read_only_cache::AdmissionSignal::Immediate)
                                    }
                                    LookupResult::Complete(Err(error)) => {
                                        Some(read_only_cache::AdmissionSignal::Failure(error))
                                    }
                                    LookupResult::Interrupted => {
                                        return Err(
                                            InterruptKind::Interrupt(Timestamp::now_utc()).into()
                                        );
                                    }
                                    LookupResult::New => None,
                                };
                            if let Some(signal) = own_admission
                                && let Some(tx) = admission.take()
                            {
                                let _ = tx.send(signal);
                            }

                            pending
                                .completion
                                .wait_for(|value| value.is_some())
                                .await
                                .map_err(|_| {
                                    WorkerExecutorError::runtime("read-only owner disappeared")
                                })?
                                .clone()
                                .expect("completion watch was observed as Some")
                        }
                    },
                    Err(error) => Err(error),
                };

                // Stale-populate guard: if the epoch bumped while the owner ran,
                // the entry we just inserted is keyed on the old epoch and is
                // already unreachable for any future lookup; a miss that ran
                // alongside a writer inserted an entry that is already expired.
                // We could leave either for the LRU; explicitly removing it keeps
                // the cache tidy.
                if let Ok(entry) = &entry_result
                    && (self.read_only_cache_epoch.load(Ordering::SeqCst) != cur_epoch
                        || entry.is_expired(tokio::time::Instant::now()))
                {
                    let me = entry.clone();
                    let _ = self
                        .read_only_cache
                        .remove_if_cached(&key, move |current| Arc::ptr_eq(current, &me))
                        .await;
                }

                // A follower owns no persisted identity. If this identity was accepted while
                // joining the cache owner, its recorded request and output still take precedence.
                match self.lookup_matching_invocation(&invocation).await? {
                    LookupResult::Complete(result) => return result,
                    LookupResult::Pending => {
                        return self.await_enqueued_invocation(idempotency_key).await;
                    }
                    LookupResult::Interrupted => {
                        return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
                    }
                    LookupResult::New => {}
                }
                match entry_result {
                    Ok(entry) if entry.output.component_revision == Some(ro.component_revision) => {
                        let output = match self
                            .state_actor
                            .observe_invocation(invocation_admission.clone(), entry.output.clone())
                            .await?
                        {
                            InvocationObservation::Observed(output) => *output,
                            InvocationObservation::UseOwnInvocation => {
                                return self
                                    .await_matching_own_invocation(&invocation, &mut admission)
                                    .await;
                            }
                        };
                        if let Some(tx) = admission.take() {
                            let _ = tx.send(read_only_cache::AdmissionSignal::Immediate);
                        }
                        return Ok(output);
                    }
                    Ok(entry) => {
                        let _ = self
                            .read_only_cache
                            .remove_if_cached(&key, move |current| Arc::ptr_eq(current, &entry))
                            .await;
                    }
                    Err(_) => {}
                }
            }
        }

        // Non-cacheable path: `NoCache` read-only methods and all
        // non-read-only invocations skip coalescing entirely.
        let pending = admission
            .as_ref()
            .map(|_| read_only_cache::PendingReadOnlyInvocation::new());
        let admission_wait = pending.clone();
        let result = self
            .invoke_owned_prefix_with_attachment(
                invocation,
                pending,
                attachment,
                false,
                false,
                Some(invocation_admission),
            )
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))??;
        if let Some(tx) = admission.take() {
            let signal = admission_wait
                .expect("admission pending exists when notifier exists")
                .admission()
                .await;
            let _ = tx.send(signal);
        }
        self.await_invocation_result(idempotency_key, result).await
    }
    /// Runs `invoke_and_await` and calls `on_admitted` once the invocation is admitted. With
    /// `expected_fingerprint`, a refusal before admission is answered `AgentNotFound` when a
    /// deletion retires this incarnation. After admission the caller already knows the
    /// invocation exists, so its outcome is returned unchanged.
    pub(crate) async fn invoke_and_await_pinned(
        self: Arc<Self>,
        invocation: AgentInvocation,
        expected_fingerprint: Option<AgentFingerprint>,
        invocation_admission: Arc<InvocationAdmission>,
        on_admitted: impl FnOnce() -> Result<(), WorkerExecutorError>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        let (admission_tx, admission_rx) = tokio::sync::oneshot::channel();
        let output = self.clone().invoke_and_await_admitted(
            invocation,
            Some(admission_tx),
            None,
            Some(invocation_admission),
        );
        let mut admitted = false;
        let output = await_scalar_invocation(output, admission_rx, || {
            admitted = true;
            on_admitted()
        })
        .await;
        if admitted {
            output
        } else {
            self.deleted_incarnation_as_not_found(expected_fingerprint, output)
                .await
        }
    }
    /// Admits `invocation` and starts the worker without waiting for the result.
    /// `requires_own_record` is set for a call that returns an invocation handle: see
    /// [`Self::invoke_with_attachment`].
    pub(crate) async fn invoke_and_start(
        self: Arc<Self>,
        invocation: AgentInvocation,
        requires_own_record: bool,
    ) -> Result<ResultOrSubscription, WorkerExecutorError> {
        self.invoke_owned_prefix(invocation, None, requires_own_record)
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
    }
    pub(in crate::worker) fn invoke_owned_prefix(
        self: &Arc<Self>,
        invocation: AgentInvocation,
        admission: Option<read_only_cache::PendingReadOnlyInvocation>,
        requires_own_record: bool,
    ) -> tasks::FinishOnDrop<'_, Result<ResultOrSubscription, WorkerExecutorError>> {
        self.invoke_owned_prefix_with_attachment(
            invocation,
            admission,
            None,
            true,
            requires_own_record,
            None,
        )
    }

    fn invoke_owned_prefix_with_attachment(
        self: &Arc<Self>,
        invocation: AgentInvocation,
        admission: Option<read_only_cache::PendingReadOnlyInvocation>,
        attachment: Option<StreamSessionAttachedRecord>,
        allow_cache: bool,
        requires_own_record: bool,
        invocation_admission: Option<Arc<InvocationAdmission>>,
    ) -> tasks::FinishOnDrop<'_, Result<ResultOrSubscription, WorkerExecutorError>> {
        let worker = self.clone();
        self.tasks.finish_on_drop(tokio::spawn(async move {
            let result = match worker
                .clone()
                .invoke_with_attachment(
                    invocation,
                    attachment,
                    allow_cache,
                    requires_own_record,
                    invocation_admission,
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    if let Some(admission) = &admission {
                        admission.publish(read_only_cache::AdmissionSignal::Failure(error.clone()));
                    }
                    return Err(error);
                }
            };
            if matches!(result, ResultOrSubscription::Pending(_)) {
                if let Err(error) = Worker::start_if_needed(worker).await {
                    if let Some(admission) = &admission {
                        admission.publish(read_only_cache::AdmissionSignal::Failure(error.clone()));
                    }
                    return Err(error);
                }
                if let Some(admission) = &admission {
                    admission.publish(read_only_cache::AdmissionSignal::Queued);
                }
            } else if let Some(admission) = &admission {
                let signal = match &result {
                    ResultOrSubscription::Finished(Err(error)) => {
                        read_only_cache::AdmissionSignal::Failure(error.clone())
                    }
                    _ => read_only_cache::AdmissionSignal::Immediate,
                };
                admission.publish(signal);
            }
            Ok(result)
        }))
    }
    /// Underlying `invoke_and_await` implementation without read-only
    /// coalescing. Used directly for non-cacheable invocations and as the
    /// per-key owner future inside the coalesced path above.
    pub(in crate::worker) async fn invoke_and_await_uncoalesced_admitted(
        self: Arc<Self>,
        invocation: AgentInvocation,
        idempotency_key: InvocationId,
        admission: Option<read_only_cache::PendingReadOnlyInvocation>,
        attachment: Option<StreamSessionAttachedRecord>,
        invocation_admission: Option<Arc<InvocationAdmission>>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        let result = self
            .invoke_owned_prefix_with_attachment(
                invocation,
                admission,
                attachment,
                true,
                false,
                invocation_admission,
            )
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))??;
        self.await_invocation_result(idempotency_key, result).await
    }
    async fn await_matching_own_invocation(
        self: Arc<Self>,
        invocation: &AgentInvocation,
        admission: &mut Option<tokio::sync::oneshot::Sender<read_only_cache::AdmissionSignal>>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        let subscription = self.events().subscribe();
        let key = Self::require_idempotency_key(invocation)?;
        match self.lookup_matching_invocation(invocation).await? {
            LookupResult::Complete(result) => {
                if let Some(tx) = admission.take() {
                    let signal = match &result {
                        Ok(_) => read_only_cache::AdmissionSignal::Immediate,
                        Err(error) => read_only_cache::AdmissionSignal::Failure(error.clone()),
                    };
                    let _ = tx.send(signal);
                }
                result
            }
            LookupResult::Pending => {
                Worker::start_if_needed(self.clone()).await?;
                if let Some(tx) = admission.take() {
                    let _ = tx.send(read_only_cache::AdmissionSignal::Queued);
                }
                self.await_invocation_result(key, ResultOrSubscription::Pending(subscription))
                    .await
            }
            LookupResult::Interrupted => Err(InterruptKind::Interrupt(Timestamp::now_utc()).into()),
            LookupResult::New => Err(WorkerExecutorError::recovery_required(
                "The invocation owning the observed key is no longer retained",
            )),
        }
    }

    pub(crate) async fn await_enqueued_invocation(
        self: Arc<Self>,
        idempotency_key: InvocationId,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        let subscription = self.events().subscribe();
        // A local RPC caller holds no task-scope bind, so a deletion may already have stopped the
        // state actor.
        let result = match self.try_lookup_invocation_result(&idempotency_key).await? {
            LookupResult::Complete(result) => ResultOrSubscription::Finished(result),
            LookupResult::Pending => ResultOrSubscription::Pending(subscription),
            LookupResult::Interrupted => {
                return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
            }
            LookupResult::New => {
                return Err(WorkerExecutorError::runtime(
                    "durable streaming acceptance did not leave its invocation pending",
                ));
            }
        };
        self.await_invocation_result(idempotency_key, result).await
    }
    pub(in crate::worker) fn require_idempotency_key(
        invocation: &AgentInvocation,
    ) -> Result<InvocationId, WorkerExecutorError> {
        invocation.idempotency_key().cloned().ok_or_else(|| {
            WorkerExecutorError::invalid_request("Invocation has no idempotency key")
        })
    }
    pub(in crate::worker) async fn lookup_matching_invocation(
        &self,
        invocation: &AgentInvocation,
    ) -> Result<LookupResult, WorkerExecutorError> {
        self.lookup_matching_invocation_of(invocation, false).await
    }

    /// Like [`Self::lookup_matching_invocation`], but a request of a route session matches the
    /// accepted one from any caller, because every client of a route shares its sessions.
    pub(in crate::worker) async fn lookup_matching_invocation_of(
        &self,
        invocation: &AgentInvocation,
        route_session: bool,
    ) -> Result<LookupResult, WorkerExecutorError> {
        let key = Self::require_idempotency_key(invocation)?;
        let result = self.try_lookup_invocation_result(&key).await?;
        if result != LookupResult::New {
            self.ensure_matching_invocation_payload_of(
                &key,
                &invocation.clone().into_parts().1,
                result.recorded_revision(),
                route_session,
            )
            .await?;
        }
        Ok(result)
    }

    /// Refuses a repeated request that differs from the accepted one. `recorded_revision` is the
    /// component revision that recorded the invocation's result, when it has one: a repeated
    /// external REST request can then observe a result accepted in another representation if
    /// that revision's result type holds no host-managed capability.
    async fn ensure_matching_invocation_payload(
        &self,
        key: &InvocationId,
        request: &AgentInvocationPayload,
        recorded_revision: Option<ComponentRevision>,
    ) -> Result<(), WorkerExecutorError> {
        self.ensure_matching_invocation_payload_of(key, request, recorded_revision, false)
            .await
    }

    async fn ensure_matching_invocation_payload_of(
        &self,
        key: &InvocationId,
        request: &AgentInvocationPayload,
        recorded_revision: Option<ComponentRevision>,
        route_session: bool,
    ) -> Result<(), WorkerExecutorError> {
        let Some(accepted) = self.accepted_invocation_payload(key).await? else {
            return Ok(());
        };
        let decode = |input: &golem_common::model::agent::AgentMethodInput| {
            self.decode_scalar_method_input(request, input)
        };
        let same = |result_admits_external_rest| {
            if route_session {
                accepted.same_route_session_request_decoding(
                    request,
                    decode,
                    result_admits_external_rest,
                )
            } else {
                accepted.same_caller_request_decoding(request, decode, result_admits_external_rest)
            }
        };
        if same(false) {
            return Ok(());
        }
        if let Some(revision) = recorded_revision
            && self
                .method_result_admits_external_rest(request, revision)
                .await?
            && same(true)
        {
            return Ok(());
        }
        Err(WorkerExecutorError::invalid_request(
            "IdempotencyConflict: invocation identity was already accepted with a different request",
        ))
    }

    /// Whether the result type of the method of `request` in the component `revision` holds no
    /// host-managed capability, so that an external REST request can receive its result.
    async fn method_result_admits_external_rest(
        &self,
        request: &AgentInvocationPayload,
        revision: ComponentRevision,
    ) -> Result<bool, WorkerExecutorError> {
        let AgentInvocationPayload::AgentMethod { method_name, .. } = request else {
            return Ok(false);
        };
        let Some(agent_type) = self.parsed_agent_id.as_ref().map(|id| &id.agent_type) else {
            return Ok(false);
        };
        let component = self
            .component_service()
            .get_metadata(self.require_component_id()?, Some(revision))
            .await?;
        let Some(agent_type) = component.metadata.find_agent_type_by_name_ref(agent_type) else {
            return Ok(false);
        };
        let Some(method) = agent_type
            .methods
            .iter()
            .find(|method| method.name == *method_name)
        else {
            return Ok(false);
        };
        Ok(method.output_schema.schema().is_none_or(|output| {
            golem_schema::schema::host_managed::find_host_managed_type(&agent_type.schema, output)
                .is_ok_and(|occurrence| occurrence.is_none())
        }))
    }

    /// Decodes a stream-free method input of `request` with the executing component's schema,
    /// so inputs captured in different representations compare by value.
    fn decode_scalar_method_input(
        &self,
        request: &AgentInvocationPayload,
        input: &golem_common::model::agent::AgentMethodInput,
    ) -> Option<golem_common::schema::SchemaValue> {
        let AgentInvocationPayload::AgentMethod { method_name, .. } = request else {
            return None;
        };
        if matches!(input, golem_common::model::agent::AgentMethodInput::Native(native) if !native.streams().is_empty())
        {
            return None;
        }
        let agent_type = &self.parsed_agent_id.as_ref()?.agent_type;
        let component = self.current_component.load();
        let agent_type = component
            .as_ref()?
            .metadata
            .find_agent_type_by_name_ref(agent_type)?;
        let method = agent_type
            .methods
            .iter()
            .find(|method| method.name == *method_name)?;
        crate::worker::invocation::decode_method_input(input, agent_type, method, None).ok()
    }

    pub(crate) fn ensure_component_agent_ingress(
        &self,
        operation: &str,
    ) -> Result<(), WorkerExecutorError> {
        if matches!(
            self.initial_worker_metadata.owner_kind,
            OwnerKind::StandaloneTool
        ) {
            return Err(WorkerExecutorError::NotAnAgent {
                agent_id: self.agent_id(),
            });
        }
        if self.initial_worker_metadata.owner_kind != OwnerKind::ComponentAgent {
            return Err(WorkerExecutorError::invalid_request(format!(
                "{operation} requires an agent owner"
            )));
        }
        Ok(())
    }

    fn ensure_invocation_owner(
        &self,
        invocation: &AgentInvocation,
    ) -> Result<(), WorkerExecutorError> {
        let kind = self.initial_worker_metadata.owner_kind;
        if kind == OwnerKind::StandaloneTool
            && let AgentInvocation::ExternalTool {
                idempotency_key,
                tool_name,
                command_path,
                ..
            } = invocation
            && !self
                .initial_worker_metadata
                .standalone_tool
                .as_ref()
                .is_some_and(|accepted| {
                    accepted.invocation_id == *idempotency_key
                        && accepted.tool_name == *tool_name
                        && accepted.command_path == *command_path
                })
        {
            return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                agent_id: self.agent_id(),
            });
        }
        let allowed = match invocation {
            AgentInvocation::ProcessOplogEntries { .. } => kind == OwnerKind::OplogProcessor,
            AgentInvocation::AgentInitialization { .. }
            | AgentInvocation::AgentMethod { .. }
            | AgentInvocation::WebhookDelivery { .. } => kind == OwnerKind::ComponentAgent,
            AgentInvocation::ExternalTool { .. } => kind != OwnerKind::OplogProcessor,
            AgentInvocation::ManualUpdate { .. }
            | AgentInvocation::LoadSnapshot { .. }
            | AgentInvocation::SaveSnapshot { .. } => !matches!(kind, OwnerKind::StandaloneTool),
        };
        if !allowed {
            if matches!(kind, OwnerKind::StandaloneTool) {
                return Err(WorkerExecutorError::NotAnAgent {
                    agent_id: self.agent_id(),
                });
            }
            return Err(WorkerExecutorError::invalid_request(
                "invocation is not supported for this execution owner kind",
            ));
        }
        Ok(())
    }

    pub async fn pending_invocations(&self) -> Vec<PendingInvocationRef> {
        self.state_actor.status().await.pending_invocations.clone()
    }

    pub async fn has_due_invocations(&self) -> bool {
        let status = self.state_actor.status().await;
        let now = Timestamp::now_utc();
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.is_due(now))
    }

    /// Reads the `PendingAgentInvocation` oplog entry referenced by `pending` and reconstructs the
    /// full invocation, downloading its payload from external storage if needed. The status record
    /// only keeps a lightweight reference, so callers that need to execute the invocation hydrate
    /// it on demand.
    ///
    /// A storage that did not answer gives `RecoveryRequired`. An entry or payload that does not
    /// decode, or another entry at the referenced index, gives `OplogFailed` for this agent.
    pub(in crate::worker) async fn hydrate_pending_invocation(
        &self,
        pending: &PendingInvocationRef,
    ) -> Result<HydratedInvocation, WorkerExecutorError> {
        let entry = self.oplog.read(pending.oplog_index).await?;
        match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id: idempotency_key,
                operation,
                payload,
                trace_id,
                trace_states,
                invocation_context,
                ancestors,
                ..
            } => {
                let operation = *operation;
                let agent_payload = self
                    .oplog
                    .download_request_classified(operation.clone(), payload.clone())
                    .await
                    .map_err(|error| {
                        self.invocation_payload_read_error(
                            "pending invocation request payload",
                            pending.oplog_index,
                            error,
                        )
                    })?;
                let invocation_context = InvocationContextStack::from_oplog_data(
                    trace_id,
                    trace_states,
                    invocation_context,
                );
                let invocation = AgentInvocation::from_parts(
                    idempotency_key,
                    agent_payload,
                    invocation_context,
                    *ancestors,
                );
                Ok(HydratedInvocation {
                    invocation,
                    operation,
                    payload,
                })
            }
            other => Err(WorkerExecutorError::oplog_failed(
                self.agent_id(),
                format!(
                    "expected a PendingAgentInvocation oplog entry at index {}, but found {other:?}",
                    pending.oplog_index
                ),
            )),
        }
    }
    /// Enqueue invocation of an exported function. Uses
    /// `UnknownAssumeMutating` as a safe default for callers without
    /// classification; the epoch is no longer bumped at enqueue time.
    pub(in crate::worker) async fn enqueue_worker_invocation(
        &self,
        invocation: AgentInvocation,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        match self
            .enqueue_worker_invocation_with_effect(
                invocation,
                read_only_cache::InvocationEffect::UnknownAssumeMutating,
                None,
            )
            .await?
        {
            EnqueueInvocationOutcome::Appended {
                stored: StoredAppend::Reported(index),
                ..
            } => Ok(index),
            EnqueueInvocationOutcome::Appended {
                stored: StoredAppend::Unreported(error),
                ..
            } => Err(error.into()),
            EnqueueInvocationOutcome::Existing => {
                unreachable!("keyless manual update admission always appends an oplog entry")
            }
        }
    }
    pub(in crate::worker) async fn pending_invocation_entry(
        &self,
        oplog: &Arc<dyn Oplog>,
        invocation: AgentInvocation,
        not_before: Option<Timestamp>,
        caller_waits: bool,
    ) -> Result<(Option<InvocationId>, OplogEntry), WorkerExecutorError> {
        let (semantic_key, idempotency_key, invocation_payload, invocation_context, ancestors) =
            into_pending_invocation_parts(invocation);
        let invocation_context = invocation_context
            .limit_depth(self.deps.config().limits.max_invocation_context_stack_depth);
        let (operation, payload) = oplog
            .upload_request(invocation_payload)
            .await
            .map_err(|e| {
                WorkerExecutorError::invalid_request(format!(
                    "Failed to upload invocation payload: {e}"
                ))
            })?;
        let invocation_context_spans = invocation_context.to_oplog_data();
        Ok((
            semantic_key,
            OplogEntry::pending_agent_invocation(
                not_before,
                idempotency_key,
                Box::new(operation),
                payload,
                invocation_context.trace_id,
                invocation_context.trace_states,
                invocation_context_spans,
                Box::new(ancestors),
                caller_waits,
            ),
        ))
    }
    /// Enqueue invocation, classified by the caller. Passing `ReadOnly` for a
    /// mutating method would skip cache invalidation and produce stale reads.
    ///
    /// For `ReadOnly`, returns the epoch captured before admission. Populating
    /// the cache later must use this captured epoch, not the current one, to
    /// avoid storing a stale result under a post-mutation epoch.
    pub(in crate::worker) async fn enqueue_worker_invocation_with_effect(
        &self,
        invocation: AgentInvocation,
        read_only_cache_effect: read_only_cache::InvocationEffect,
        not_before: Option<Timestamp>,
    ) -> Result<EnqueueInvocationOutcome, WorkerExecutorError> {
        self.enqueue_worker_invocation_with_attachment(
            invocation,
            read_only_cache_effect,
            not_before,
            None,
            true,
        )
        .await
    }

    pub(in crate::worker) async fn enqueue_worker_invocation_with_attachment(
        &self,
        invocation: AgentInvocation,
        read_only_cache_effect: read_only_cache::InvocationEffect,
        not_before: Option<Timestamp>,
        attachment: Option<StreamSessionAttachedRecord>,
        caller_waits: bool,
    ) -> Result<EnqueueInvocationOutcome, WorkerExecutorError> {
        self.enqueue_worker_invocation_admitted(
            invocation,
            read_only_cache_effect,
            not_before,
            attachment,
            None,
            caller_waits,
        )
        .await
    }

    pub async fn enqueue_worker_invocation_admitted(
        &self,
        invocation: AgentInvocation,
        read_only_cache_effect: read_only_cache::InvocationEffect,
        not_before: Option<Timestamp>,
        attachment: Option<StreamSessionAttachedRecord>,
        invocation_admission: Option<Arc<InvocationAdmission>>,
        caller_waits: bool,
    ) -> Result<EnqueueInvocationOutcome, WorkerExecutorError> {
        self.ensure_invocation_owner(&invocation)?;
        let invocation_admission = match invocation_admission {
            Some(admission) => Some(admission),
            None if invocation.idempotency_key().is_some() => Some(
                self.state_actor
                    .begin_invocation_admission(&invocation, None)
                    .await?,
            ),
            None => None,
        };
        // Carried on the span so the two sides of the hand-off share a searchable
        // key: the execution runs in its own trace, linked rather than nested, so
        // `idempotency_key` is what joins them. Left unset rather than empty when
        // there is none, so a search for one key cannot collide with every
        // keyless enqueue.
        let span = span!(
            Level::INFO,
            "enqueue_invocation",
            agent_id = %self.owned_agent_id.agent_id,
            idempotency_key = tracing::field::Empty,
            // Pairs with the `consumer` span the invocation loop creates when it
            // picks the work up.
            otel.kind = "producer"
        );
        if let Some(idempotency_key) = invocation.idempotency_key() {
            span.record("idempotency_key", tracing::field::display(idempotency_key));
        }

        async {
            self.accept_ephemeral_invocation(&invocation)?;
            let instance_guard = self.lock_non_stopping_worker_owned().await;

            if instance_guard.ensure_not_deleting().is_err() {
                return Err(WorkerExecutorError::invalid_request(
                    "Cannot enqueue invocation to a deleting worker",
                ));
            };
            if self.owner_retirement_requested.is_cancelled() {
                return Err(self.retirement_error());
            }

            if let Some(err) = instance_guard.startup_failure().cloned() {
                drop(instance_guard);
                if matches!(invocation, AgentInvocation::ManualUpdate { .. })
                    && let Some(refusal) = UpdateRefusal::of_manual_update(
                        self.try_get_repaired_status().await?.status,
                    )
                {
                    return Err(refusal.error());
                }
                if self.agent_mode() == AgentMode::Ephemeral {
                    crate::metrics::ephemeral::record_inactive_invocation_failure();
                }
                return Err(err);
            }

            if let Some(idempotency_key) = invocation.idempotency_key()
                && let recorded = self.lookup_invocation_result(idempotency_key).await?
                && recorded != LookupResult::New
            {
                self.ensure_matching_invocation_payload(
                    idempotency_key,
                    &invocation.clone().into_parts().1,
                    recorded.recorded_revision(),
                )
                .await?;
                if let Some(attachment) = &attachment {
                    self.ensure_matching_stream_attachment(attachment).await?;
                }
                return Ok(EnqueueInvocationOutcome::Existing);
            }

            // A never-live agent accepts no new work. A known invocation ID still answers
            // above, from the recorded result. The mark never changes, so this check holds for
            // the keyed append below.
            if self.never_live() {
                return Err(WorkerExecutorError::AgentNeverLive {
                    agent_id: self.owned_agent_id.agent_id,
                });
            }

            let caller_payload = invocation.clone().into_parts().1;
            // Only callers' requests are checked: a method or a tool, not a manual update or work
            // of the executor itself. A scheduled invocation is never refused, and an ephemeral
            // agent runs only the invocation that created it.
            let admission_request = (not_before.is_none()
                && self.agent_mode() == AgentMode::Durable)
                .then(|| caller_payload.operation())
                .flatten()
                .filter(|operation| {
                    matches!(
                        operation,
                        golem_common::model::InvocationOperation::Method(_)
                            | golem_common::model::InvocationOperation::Tool(_)
                    )
                })
                .map(|operation| {
                    let ancestors_here = invocation
                        .ancestors()
                        .on(&self.owned_agent_id.agent_id)
                        .cloned()
                        .collect::<std::collections::BTreeSet<_>>();
                    (ancestors_here, operation)
                });
            // Advisory: refuses a request to a full agent before its payload is uploaded, so
            // retries against a full agent upload nothing. The append job decides. A request
            // whose call tree lists the agent is never refused for the bound.
            if let Some((ancestors_here, _)) = &admission_request
                && ancestors_here.is_empty()
            {
                let limits = &self.deps.config().limits;
                if super::invocation_loop::pending_bound_full(
                    &*self.state_actor.try_status().await?,
                    limits.max_pending_invocations_per_agent,
                    Timestamp::now_utc(),
                ) {
                    return Err(WorkerExecutorError::PendingBoundFull {
                        agent_id: self.owned_agent_id.agent_id,
                        retry_after_seconds: limits.pending_bound_retry_after.as_secs(),
                    });
                }
            }
            let (semantic_idempotency_key, entry) = self
                .pending_invocation_entry(&self.oplog, invocation, not_before, caller_waits)
                .await?;

            // Snapshot the epoch for a later read-only cache fill. Keyed admission releases and
            // reacquires the worker lifecycle lock below; that staleness is safe because
            // `populate_read_only_cache` rechecks the epoch before publishing the result. Mutating
            // invocations no longer bump here — the bump happens on *successful completion* in
            // `DurableWorkerCtx::on_agent_invocation_success`, so a cached
            // read-only result stays serviceable while the mutation is queued
            // or running.
            let read_only_epoch_snapshot = match read_only_cache_effect {
                read_only_cache::InvocationEffect::ReadOnly => {
                    Some(self.read_only_cache_epoch.load(Ordering::SeqCst))
                }
                read_only_cache::InvocationEffect::Mutating
                | read_only_cache::InvocationEffect::UnknownAssumeMutating => None,
            };

            let stored = if let Some(idempotency_key) = semantic_idempotency_key.as_ref() {
                drop(instance_guard);
                loop {
                    let status = self.state_actor.try_status().await?;
                    let recorded = self.try_lookup_invocation_result(idempotency_key).await?;
                    if recorded != LookupResult::New {
                        self.ensure_matching_invocation_payload(
                            idempotency_key,
                            &caller_payload,
                            recorded.recorded_revision(),
                        )
                        .await?;
                        if let Some(attachment) = &attachment {
                            self.ensure_matching_stream_attachment(attachment).await?;
                        }
                        return Ok(EnqueueInvocationOutcome::Existing);
                    }
                    let current = self.last_known_status.load();
                    if current.invocation_results.change_generation()
                        != status.invocation_results.change_generation()
                        || current.invocation_results.revert_generation()
                            != status.invocation_results.revert_generation()
                    {
                        continue;
                    }
                    drop(current);
                    let instance_guard = self.lock_non_stopping_worker_owned().await;
                    if instance_guard.ensure_not_deleting().is_err() {
                        return Err(WorkerExecutorError::invalid_request(
                            "Cannot enqueue invocation to a deleting worker",
                        ));
                    }
                    if self.owner_retirement_requested.is_cancelled() {
                        return Err(self.retirement_error());
                    }
                    if status.status == AgentStatus::Failed
                        && status.last_error_kind == Some(OplogErrorKind::Recovery)
                    {
                        let mut startup_events = self.events().subscribe();
                        if let Some(start_attempt) = self.pending_startup_attempt() {
                            // Wait for this recovery, not for already queued methods to finish.
                            drop(instance_guard);
                            startup_events
                                .wait_for(|event| match event {
                                    Event::WorkerLoaded {
                                        agent_id,
                                        start_attempt: completed_attempt,
                                        result,
                                    } if *agent_id == self.agent_id()
                                        && *completed_attempt == start_attempt =>
                                    {
                                        Some(result.clone())
                                    }
                                    _ => None,
                                })
                                .await
                                .map_err(|error| {
                                    WorkerExecutorError::unknown(format!(
                                        "Failed to receive worker startup result: {error}"
                                    ))
                                })??;
                            continue;
                        }
                    }
                    let admission = match &admission_request {
                        Some((ancestors_here, operation)) => Some(
                            self.append_admission(
                                status.component_revision,
                                ancestors_here.clone(),
                                operation.clone(),
                                caller_waits,
                            )
                            .await?,
                        ),
                        None => None,
                    };
                    match self
                        .state_actor
                        .append_invocation_if_version(
                            entry.clone(),
                            invocation_admission.clone(),
                            attachment.clone(),
                            *idempotency_key,
                            status.invocation_results.change_generation(),
                            status.invocation_results.revert_generation(),
                            admission,
                            instance_guard,
                        )
                        .await?
                    {
                        InvocationAppendOutcome::Retry => continue,
                        InvocationAppendOutcome::Appended(stored) => break stored,
                    }
                }
            } else {
                // A keyless update has no key to look up after a failed report, so the stored
                // entry is reported as stored, and the loop is woken for it.
                self.state_actor
                    .append_manual_update(entry, instance_guard)
                    .await
                    .inspect_err(|error| {
                        self.retire_if_shard_lost(error);
                    })?
            };
            if let StoredAppend::Unreported(_) = stored {
                return Ok(EnqueueInvocationOutcome::Appended {
                    stored,
                    read_only_epoch: read_only_epoch_snapshot,
                });
            }

            if let Some(idempotency_key) = semantic_idempotency_key {
                // Captured here, inside the producer span, because a consumer links
                // back to the *creation context* of the work rather than to wherever
                // the caller happened to call from.
                // Captured before taking the lock: `capture_current` reaches into the
                // tracing registry, which has no business happening inside this map's
                // critical section. Same-worker enqueues are already serialized by the
                // instance guard held above, so this keeps the critical section
                // minimal rather than fixing measurable contention.
                let origin = TraceOrigin::capture_current();
                self.external_invocation_origins
                    .write()
                    .await
                    .insert(idempotency_key, origin);
            }

            Ok(EnqueueInvocationOutcome::Appended {
                stored,
                read_only_epoch: read_only_epoch_snapshot,
            })
        }
        .instrument(span)
        .await
    }

    /// The admission checks of a new invocation request against the agent at
    /// `component_revision`: the configured bounds, and, for a request whose call tree lists the
    /// agent, whether its agent type is serial.
    async fn append_admission(
        &self,
        component_revision: ComponentRevision,
        ancestors_here: std::collections::BTreeSet<golem_common::base_model::AncestorInvocation>,
        operation: golem_common::model::InvocationOperation,
        caller_waits: bool,
    ) -> Result<super::state_actor::AppendAdmission, WorkerExecutorError> {
        let limits = &self.deps.config().limits;
        let policy = if ancestors_here.is_empty() {
            None
        } else {
            Some((
                super::invocation_loop::AdmissionPolicy::new(
                    limits.max_running_invocations_per_agent,
                    self.invocation_overlap_at(component_revision).await?,
                ),
                component_revision,
            ))
        };
        Ok(super::state_actor::AppendAdmission {
            policy,
            ancestors_here,
            operation,
            caller_waits,
            agent_work_runs: self.agent_work_window.clone(),
            held: self.held_invocations.clone(),
            pending_bound: limits.max_pending_invocations_per_agent,
            pending_bound_retry_after: limits.pending_bound_retry_after,
        })
    }

    /// Whether an `await()` on the pending invocation `key` from the call tree `ancestors` would
    /// wait for an invocation of that call tree on this agent
    /// ([`super::invocation_loop::AdmissionPolicy::await_reenters`]).
    pub(crate) async fn await_reenters(
        &self,
        key: &InvocationId,
        ancestors: &golem_common::base_model::InvocationAncestors,
    ) -> Result<bool, WorkerExecutorError> {
        let ancestors_here = ancestors
            .on(&self.owned_agent_id.agent_id)
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let agent_work_runs = self.agent_work_runs();
        let status = self.state_actor.try_status().await?;
        if !super::invocation_loop::occupies(&ancestors_here, &status.running, agent_work_runs)
            && !self.held_invocations.holds_any(&ancestors_here)
        {
            return Ok(false);
        }
        let policy = super::invocation_loop::AdmissionPolicy::new(
            self.deps.config().limits.max_running_invocations_per_agent,
            self.invocation_overlap_at(status.component_revision)
                .await?,
        );
        Ok(policy.await_reenters(
            &status,
            key,
            &ancestors_here,
            agent_work_runs,
            &self.held_invocations,
            Timestamp::now_utc(),
        ))
    }

    /// Whether the invocations of the agent overlap at `component_revision`.
    async fn invocation_overlap_at(
        &self,
        component_revision: ComponentRevision,
    ) -> Result<crate::durable_host::replay_state::InvocationOverlap, WorkerExecutorError> {
        Ok(match (&self.parsed_agent_id, self.component_id()) {
            (None, _) | (_, None) => {
                crate::durable_host::replay_state::InvocationOverlap::of_agent_type(None)
            }
            (Some(agent_id), Some(component_id)) => {
                let component = self
                    .component_service()
                    .get_metadata(component_id, Some(component_revision))
                    .await?;
                crate::durable_host::replay_state::InvocationOverlap::of_agent_type(
                    component
                        .metadata
                        .find_agent_type_by_name_ref(&agent_id.agent_type),
                )
            }
        })
    }

    /// Commits scheduled work without starting the guest. Retrying acceptance repairs its wake
    /// from the committed entry, so a retry cannot replace the original input or deadline.
    pub async fn schedule_invocation(
        &self,
        invocation: AgentInvocation,
        scheduled_at: jiff::Timestamp,
    ) -> Result<ScheduleId, WorkerExecutorError> {
        if !matches!(invocation, AgentInvocation::ExternalTool { .. }) {
            self.ensure_component_agent_ingress("scheduled invocation")?;
        }
        let admission = self
            .state_actor
            .begin_invocation_admission(&invocation, None)
            .await?;
        let key = Self::require_idempotency_key(&invocation)?;
        let fingerprint = self.initial_worker_metadata.fingerprint;
        let schedule_id = ScheduleId::for_invocation(fingerprint, &key);
        // A same-key retry is accepted again, also from an ephemeral agent that has already begun
        // its execution and accepts nothing new.
        if self.lookup_matching_invocation(&invocation).await? == LookupResult::New {
            let deadline = scheduled_invocation_deadline(scheduled_at)?;
            if let EnqueueInvocationOutcome::Appended {
                stored: StoredAppend::Unreported(error),
                ..
            } = self
                .enqueue_worker_invocation_admitted(
                    invocation,
                    read_only_cache::InvocationEffect::UnknownAssumeMutating,
                    Some(deadline),
                    None,
                    Some(admission),
                    true,
                )
                .await?
            {
                // This request's own commit stored this deadline even though its report failed.
                self.register_invocation_wake(key, deadline).await?;
                return Err(error.into());
            }
        }
        // A local caller holds no task-scope bind, so a deletion or a retirement may have stopped
        // the state actor after the enqueue. Failing here leaves the wake to a same-key retry,
        // which is accepted again and registers the wake of the committed invocation.
        let status = self.try_get_repaired_status().await?;
        if let Some(pending) = status
            .pending_invocations
            .iter()
            .find(|pending| pending.has_idempotency_key(&key))
            && let Some(deadline) = pending.not_before
        {
            self.register_invocation_wake(key, deadline).await?;
        }
        Ok(schedule_id)
    }

    /// Appends `send` to the existing owner `owned_agent_id` of the pinned fingerprint, and
    /// answers only after a commit stored it. The owner is neither created nor started to accept
    /// the send. A running owner is signalled in the same serialized job; the start of a
    /// sleeping one is requested after the commit and is not awaited. A promise send that finds
    /// the value of an earlier send requests the start again, because the start of the earlier
    /// send can be lost after its commit. A failed owner keeps the send and stays failed, so the
    /// send waits for its recovery.
    ///
    /// The send is bound to the task scope of the owner's generation, so a deletion or a
    /// retirement stops it before it stops the owner's oplog.
    pub async fn send_to_owner<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        send: OwnerSend,
    ) -> Result<SendOutcome, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        let (worker, _response_lease) = Self::get_exact_existing_suspended_for_response(
            deps,
            owned_agent_id,
            expected_fingerprint,
        )
        .await?;
        let result = {
            // The scope ends before the refusal below, so the stop that ended it does not wait
            // for the refusal.
            let scope = tasks::TaskScope::default();
            match scope.bind(&worker.tasks) {
                Ok(()) => {
                    scope
                        .run(async {
                            let outcome = worker.append_send(send).await?;
                            if matches!(
                                outcome,
                                SendOutcome::Accepted
                                    | SendOutcome::Refused(SendRefusal::PromiseAlreadySent)
                            ) {
                                worker.request_start_after_send().await;
                            }
                            Ok(outcome)
                        })
                        .await
                }
                Err(_) => None,
            }
        };
        match result {
            Some(result) => result,
            None => Err(worker.stopped_send_error().await),
        }
    }

    /// Requests the start of an owner that holds a stored send, unless it is failed or exited.
    async fn request_start_after_send(self: &Arc<Self>) {
        let failed = matches!(
            self.last_known_status.load().status,
            AgentStatus::Failed | AgentStatus::Exited
        ) || self.instance.lock().await.startup_failure().is_some();
        if !failed && let Err(error) = Self::start_if_needed(self.clone()).await {
            warn!(
                agent_id = %self.owned_agent_id,
                error = %error,
                "Failed to start the owner after a stored send"
            );
        }
    }

    /// The refusal of a send that the teardown of the owner's generation stopped.
    async fn stopped_send_error(&self) -> WorkerExecutorError {
        if self.retired_for_lost_shard() || self.owner_retirement_requested.is_cancelled() {
            self.retirement_error()
        } else if self.deletion_owns_retirement().await {
            WorkerExecutorError::invalid_request("Worker is being deleted")
        } else {
            WorkerExecutorError::runtime("The owner stopped before it answered the send")
        }
    }

    async fn append_send(&self, send: OwnerSend) -> Result<SendOutcome, WorkerExecutorError> {
        let number = match &send {
            OwnerSend::WebhookDelivery { webhook_number, .. } => *webhook_number,
            OwnerSend::PromiseValue { number, .. } => *number,
        };
        let outcome = self.append_send_to_status(send).await?;
        self.resolve_unknown_target(number, outcome).await
    }

    /// Answers a send that the status refused as a send to an unknown webhook or promise
    /// `number`. A finished target that left the recent set of the status is answered from the
    /// webhook and promise index. The refusal stays when the status evicted no finished target,
    /// when the owner never gave out `number`, or when `number` names an open target of the
    /// other kind.
    async fn resolve_unknown_target(
        &self,
        number: u64,
        outcome: SendOutcome,
    ) -> Result<SendOutcome, WorkerExecutorError> {
        let refusal = match outcome {
            SendOutcome::Refused(
                refusal @ (SendRefusal::UnknownWebhook | SendRefusal::UnknownPromise),
            ) => refusal,
            outcome => return Ok(outcome),
        };
        let status = self.try_get_repaired_status().await?;
        if !status.finished_targets.evicted()
            || status
                .next_webhook_or_promise_number
                .is_some_and(|next| number >= next)
            || status.webhooks.contains_key(&number)
            || status.promises.contains_key(&number)
        {
            return Ok(SendOutcome::Refused(refusal));
        }
        let finished = match status.finished_targets.get(number) {
            Some(record) => Some(record.clone()),
            None => self.lookup_finished_target(&status, number).await?,
        };
        let refusal = match (refusal, finished.map(|record| record.target)) {
            (SendRefusal::UnknownWebhook, Some(FinishedTarget::Webhook(webhook))) => {
                SendRefusal::WebhookNotOpen(webhook.state)
            }
            (SendRefusal::UnknownPromise, Some(FinishedTarget::Promise(_))) => {
                SendRefusal::PromiseAlreadySent
            }
            (refusal, _) => refusal,
        };
        Ok(SendOutcome::Refused(refusal))
    }

    /// The finished webhook or promise `number` in the webhook and promise index, which a
    /// catch-up first moves to `status` when it does not cover it. An index that is still
    /// incomplete after the catch-up is a transient error, never a miss: a miss would refuse a
    /// finished target as unknown.
    async fn lookup_finished_target(
        &self,
        status: &AgentStatusRecord,
        number: u64,
    ) -> Result<Option<FinishedTargetRecord>, WorkerExecutorError> {
        let worker_service = self.deps.worker_service();
        let fingerprint = self.initial_worker_metadata.fingerprint;
        match worker_service
            .lookup_webhook_and_promise_index(&self.owned_agent_id, fingerprint, status, number)
            .await
        {
            Ok(FinishedTargetLookup::Found(record)) => return Ok(Some(record)),
            Ok(FinishedTargetLookup::DefinitiveMiss) => return Ok(None),
            Ok(FinishedTargetLookup::Incomplete) | Err(_) => {}
        }
        let detail = match worker_service
            .catch_up_webhook_and_promise_index(
                &self.owned_agent_id,
                self.agent_mode(),
                fingerprint,
                status,
            )
            .await
        {
            Ok(()) => match worker_service
                .lookup_webhook_and_promise_index(&self.owned_agent_id, fingerprint, status, number)
                .await
            {
                Ok(FinishedTargetLookup::Found(record)) => return Ok(Some(record)),
                Ok(FinishedTargetLookup::DefinitiveMiss) => return Ok(None),
                Ok(FinishedTargetLookup::Incomplete) => {
                    "the webhook and promise index is incomplete after catch-up".to_string()
                }
                Err(error) => error,
            },
            Err(
                error @ (WorkerExecutorError::OplogFailed { .. }
                | WorkerExecutorError::RecoveryRequired { .. }),
            ) => return Err(error),
            Err(error) => error.to_string(),
        };
        Err(UnreadableOplog::new(
            &self.agent_id(),
            OplogReadError::source_unavailable(
                OplogReadSource::Other("webhook and promise index"),
                detail,
            ),
        )
        .into())
    }

    async fn append_send_to_status(
        &self,
        send: OwnerSend,
    ) -> Result<SendOutcome, WorkerExecutorError> {
        match send {
            OwnerSend::WebhookDelivery {
                invocation_id,
                webhook_number,
                request,
                caller,
            } => {
                let invocation = AgentInvocation::WebhookDelivery {
                    idempotency_key: invocation_id,
                    webhook_number,
                    accepted_at: Timestamp::now_utc(),
                    request: Box::new(request),
                    caller,
                };
                self.ensure_invocation_owner(&invocation)?;
                let target = SendTarget::Webhook {
                    number: webhook_number,
                    invocation_id,
                };
                let mut uploaded = None;
                let result = self
                    .append_delivery(invocation_id, invocation, target, &mut uploaded)
                    .await;
                if let Some(entry) = uploaded {
                    self.delete_unappended_send(entry).await;
                }
                result
            }
            OwnerSend::PromiseValue { number, value } => {
                // A never-live agent accepts no new work.
                if self.never_live() {
                    return Err(WorkerExecutorError::AgentNeverLive {
                        agent_id: self.owned_agent_id.agent_id,
                    });
                }
                let target = SendTarget::Promise { number };
                let status = self.try_get_repaired_status().await?;
                if let Some(outcome) = send_decision(&status, &target) {
                    return Ok(outcome);
                }
                let schema_entry = status.promises[&number].schema_entry;
                drop(status);
                let OplogEntry::PromiseCreated { schema, .. } =
                    self.oplog.read(schema_entry).await?
                else {
                    return Err(WorkerExecutorError::runtime(format!(
                        "the schema entry {schema_entry} of promise {number} is not a PromiseCreated entry"
                    )));
                };
                let schema = self
                    .oplog
                    .download_payload(schema)
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
                if let Err(errors) =
                    golem_common::schema::validation::validate_value(&schema, &schema.root, &value)
                {
                    let errors = errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Ok(SendOutcome::Refused(SendRefusal::ValueDoesNotMatchSchema(
                        errors,
                    )));
                }
                let value = self
                    .oplog
                    .upload_payload_owned(TypedSchemaValue::new(schema, value))
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
                let entry = OplogEntry::promise_completed(number, value);
                let instance_guard = match self.lock_for_send().await {
                    Ok(instance_guard) => instance_guard,
                    Err(error) => {
                        self.delete_unappended_send(entry).await;
                        return Err(error);
                    }
                };
                // A failed append can still have stored the value, so only a decided refusal
                // and a failure before the append delete it.
                match self
                    .state_actor
                    .append_send(entry.clone(), target, instance_guard)
                    .await
                {
                    Ok(SendOutcome::Accepted) => Ok(SendOutcome::Accepted),
                    Ok(outcome) => {
                        self.delete_unappended_send(entry).await;
                        Ok(outcome)
                    }
                    Err(SendAppendError::NotStored(error)) => {
                        self.delete_unappended_send(entry).await;
                        Err(error)
                    }
                    Err(SendAppendError::MaybeStored(error)) => Err(error),
                }
            }
        }
    }

    /// Appends the webhook delivery `invocation`, deduplicated like keyed admission: the lookup
    /// reads every result of the owner, and the append is retried when a result changed, or
    /// another send stored the delivery, after the lookup. A known invocation ID answers before
    /// a never-live owner or the webhook's record refuses the delivery, and both refuse it before
    /// its request is uploaded.
    ///
    /// `uploaded` holds the uploaded delivery while no append can have stored it. It is empty
    /// after the append stored the delivery or failed, because a failed commit can still have
    /// stored it. A job that failed before the append keeps it.
    async fn append_delivery(
        &self,
        invocation_id: InvocationId,
        invocation: AgentInvocation,
        target: SendTarget,
        uploaded: &mut Option<OplogEntry>,
    ) -> Result<SendOutcome, WorkerExecutorError> {
        let caller_payload = invocation.clone().into_parts().1;
        loop {
            let status = self.try_get_repaired_status().await?;
            let recorded = self.try_lookup_invocation_result(&invocation_id).await?;
            if recorded != LookupResult::New {
                self.ensure_matching_invocation_payload(
                    &invocation_id,
                    &caller_payload,
                    recorded.recorded_revision(),
                )
                .await?;
                return Ok(SendOutcome::AlreadyAccepted);
            }
            if self.never_live() {
                return Err(WorkerExecutorError::AgentNeverLive {
                    agent_id: self.owned_agent_id.agent_id,
                });
            }
            match send_decision(&status, &target) {
                // Another send stored the delivery after the status read: look it up again.
                Some(SendOutcome::AlreadyAccepted) => continue,
                Some(outcome) => return Ok(outcome),
                None => {}
            }
            let delivery = match uploaded.as_ref() {
                Some(entry) => entry.clone(),
                None => {
                    let (_, entry) = self
                        .pending_invocation_entry(&self.oplog, invocation.clone(), None, false)
                        .await?;
                    *uploaded = Some(entry.clone());
                    entry
                }
            };
            let appended = self
                .state_actor
                .append_delivery_if_version(
                    delivery,
                    target,
                    ResultGenerations::of(&status),
                    self.lock_for_send().await?,
                )
                .await;
            match appended {
                Ok(DeliveryAppendOutcome::Retry) => continue,
                Ok(DeliveryAppendOutcome::Decided(outcome)) => {
                    if outcome == SendOutcome::Accepted {
                        *uploaded = None;
                    }
                    return Ok(outcome);
                }
                Err(SendAppendError::NotStored(error)) => return Err(error),
                Err(SendAppendError::MaybeStored(error)) => {
                    *uploaded = None;
                    return Err(error);
                }
            }
        }
    }

    /// Deletes the external payload of a send that no append stored, the request of a webhook
    /// delivery or the value of a promise send, so a refused send leaves no payload behind.
    async fn delete_unappended_send(&self, entry: OplogEntry) {
        if let OplogEntry::PendingAgentInvocation {
            payload:
                OplogPayload::External {
                    payload_id,
                    md5_hash,
                    ..
                },
            ..
        }
        | OplogEntry::PromiseCompleted {
            value:
                OplogPayload::External {
                    payload_id,
                    md5_hash,
                    ..
                },
            ..
        } = entry
            && let Err(error) = self.oplog.delete_raw_payload(payload_id, md5_hash).await
        {
            warn!(
                agent_id = %self.owned_agent_id,
                error = %error,
                "Failed to delete the payload of a send that was not stored"
            );
        }
    }

    /// The lifecycle of an owner that is not deleted or retired, for an append of a send.
    async fn lock_for_send(&self) -> Result<OwnedMutexGuard<WorkerLifecycle>, WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker_owned().await;
        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot send to a deleting worker",
            ));
        }
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }
        Ok(instance_guard)
    }

    /// Registers the wakes of every committed future invocation. Scheduler storage keeps an
    /// existing entry for the same schedule id, so this only restores wakes that were lost
    /// between the pending commit and the wake insert. A wake registered for an entry cancelled
    /// meanwhile finds no pending entry at delivery and is acknowledged without effect.
    pub async fn register_pending_invocation_wakes(&self) {
        // Construction publishes before this runs, so deletion may already have stopped the actor.
        let Ok(Some(status)) = self.state_actor.observe_status().await else {
            return;
        };
        // A begun ephemeral agent never runs its pending work again.
        if self.agent_mode() == AgentMode::Ephemeral && status.ephemeral_execution_begun {
            return;
        }
        let scheduled = status
            .pending_invocations
            .iter()
            .filter_map(|pending| Some((*pending.idempotency_key()?, pending.not_before?)))
            .collect::<Vec<_>>();
        for (key, deadline) in scheduled {
            if let Err(error) = self.register_invocation_wake(key, deadline).await {
                tracing::error!(
                    agent_id = %self.owned_agent_id,
                    invocation_id = %key,
                    error = %error,
                    "Failed to register pending invocation wake"
                );
            }
        }
    }

    async fn register_invocation_wake(
        &self,
        key: InvocationId,
        deadline: Timestamp,
    ) -> Result<(), WorkerExecutorError> {
        let fingerprint = self.initial_worker_metadata.fingerprint;
        let scheduled_at = invocation_wake_time(deadline)?;
        self.deps
            .scheduler_service()
            .schedule_with_id(
                ScheduleId::for_invocation(fingerprint, &key),
                scheduled_at,
                ScheduledAction::WakeInvocation {
                    owned_agent_id: self.owned_agent_id.clone(),
                    idempotency_key: key,
                    target_worker_fingerprint: fingerprint,
                },
            )
            .await;
        Ok(())
    }

    pub(in crate::worker) fn accept_ephemeral_invocation(
        &self,
        invocation: &AgentInvocation,
    ) -> Result<(), WorkerExecutorError> {
        let idempotency_key = match invocation {
            AgentInvocation::AgentMethod {
                idempotency_key, ..
            }
            | AgentInvocation::ExternalTool {
                idempotency_key, ..
            } => idempotency_key,
            _ => return Ok(()),
        };
        if self.agent_mode() != AgentMode::Ephemeral {
            return Ok(());
        }

        let mut state = self.ephemeral_invocation.lock().unwrap();
        let result = state.accept(idempotency_key);
        if result.is_err() {
            crate::metrics::ephemeral::record_inactive_invocation_failure();
        }
        result
    }
    /// Lists the node at `path`. The listing runs on the caller's task beside the invocations of the
    /// agent and sees its files as they are, partial writes included.
    pub async fn get_file_system_node(
        self: &Arc<Self>,
        path: CanonicalFilePath,
    ) -> Result<GetFileSystemNodeResult, WorkerExecutorError> {
        loop {
            let reads = self.await_resident_reads().await?;
            let result = crate::durable_host::get_file_system_node(reads.generation(), &path).await;
            // A residency that ended under the listing leaves it for the next residency.
            if result.is_err() && self.external_reads.ended(&reads) {
                continue;
            }
            return result;
        }
    }
    /// Refuses an inspection that would be the first start of an ephemeral agent: it would run
    /// the constructor before a schedule whose commit the caller may still be repairing. A
    /// worker that a delete has claimed gives the deletion error, as starting it would.
    pub(crate) async fn ensure_inspection_may_start(
        &self,
        owner: Option<&NewOwner>,
    ) -> Result<(), WorkerExecutorError> {
        {
            let instance = self.instance.lock().await;
            instance.ensure_not_deleting()?;
            self.ensure_owns_key(owner)?;
        }
        if self.agent_mode() != AgentMode::Ephemeral {
            return Ok(());
        }
        let status = self.state_actor.try_status().await?;
        if super::invocation_loop::ephemeral_inspection_may_start(
            &status,
            &InvocationId::constructor(self.initial_worker_metadata.fingerprint),
            Timestamp::now_utc(),
        ) {
            Ok(())
        } else {
            Err(WorkerExecutorError::invalid_request(
                "Cannot inspect an ephemeral agent before it starts executing",
            ))
        }
    }

    /// The published residency that an external read or listing runs against. Without one the
    /// request waits in the queue, which starts an unloaded worker, until the invocation loop
    /// publishes one. The loop publishes under the queue lock, so a request either finds the
    /// residency or is answered by its publication.
    async fn await_resident_reads(
        self: &Arc<Self>,
    ) -> Result<external_reads::ResidentReads, WorkerExecutorError> {
        loop {
            let instance_guard = self.lock_non_stopping_worker().await;

            if instance_guard.ensure_not_deleting().is_err() {
                return Err(WorkerExecutorError::invalid_request(
                    "Cannot access filesystem of a deleting worker",
                ));
            };
            if self.owner_retirement_requested.is_cancelled() {
                return Err(self.retirement_error());
            }

            if let Some(err) = instance_guard.startup_failure() {
                return Err(err.clone());
            }

            let status = self.state_actor.try_status().await?;
            Self::ensure_not_failed(&self.deps, &self.owned_agent_id, self.agent_mode(), &status)
                .await?;

            let mut queue = self.queue.write().await;
            if let Some(reads) = self.external_reads.resident() {
                return Ok(reads);
            }
            let receiver = queue.wait_for_residency();
            drop(queue);

            if let WorkerInstance::Running(running) = instance_guard.state() {
                running.sender.send(WorkerCommand::WorkAvailable).unwrap();
            };

            let needs_start = matches!(instance_guard.state(), WorkerInstance::Unloaded { .. });
            drop(instance_guard);
            if needs_start {
                Self::start_if_needed(self.clone()).await?;
            }
            receiver
                .await
                .map_err(|_| WorkerExecutorError::runtime("Filesystem inspection stopped"))??;
        }
    }
    /// The number of transient commands, such as wallet reads and the residency waits of file
    /// reads and listings, that wait in the worker's queue.
    #[doc(hidden)]
    pub async fn queued_command_count_for_test(&self) -> usize {
        self.queue.read().await.len()
    }
    pub async fn get_wallet_cards(&self) -> Result<Vec<StoredCard>, WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;

        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot access wallet of a deleting worker",
            ));
        };

        if let Some(err) = instance_guard.startup_failure() {
            return Err(err.clone());
        }

        let (sender, receiver) = oneshot::channel();

        self.queue
            .write()
            .await
            .push_back(QueuedWorkerInvocation::GetWalletCards { sender });

        if let WorkerInstance::Running(running) = instance_guard.state() {
            running.sender.send(WorkerCommand::WorkAvailable).unwrap();
        };

        drop(instance_guard);

        // A stop answers or keeps a queued read. Its reply is dropped only when the invocation
        // loop is dropped at executor shutdown, or unwinds from a panic, whose error a retry then
        // gets. The caller retries the read on the agent's next owner.
        let mut wallet = receiver
            .await
            .map_err(|_| WorkerExecutorError::ShardingNotReady)??;
        // The guard is dropped, so a deletion can stop the state actor before this read. A stopped
        // actor that no deletion of this worker and no lost shard explains is retried in the same
        // way: the executor is shutting down, or a deletion through a newer worker of the same
        // oplog stopped it, and the retry then finds the agent missing.
        let status = match self.try_get_last_known_status().await {
            Err(WorkerExecutorError::Runtime { .. }) => Err(WorkerExecutorError::ShardingNotReady),
            status => status,
        }?;
        let revoked_cards = status
            .pending_card_events
            .iter()
            .filter_map(|pending_event| match &pending_event.event {
                QueuedCardEvent::Revoke(event) => Some(event.card_id),
                QueuedCardEvent::Install(_)
                | QueuedCardEvent::TransferStarted(_)
                | QueuedCardEvent::TransferReceived(_) => None,
            })
            .collect::<HashSet<_>>();
        wallet.retain(|card| !revoked_cards.contains(&card.card_id()));
        Ok(wallet)
    }
    /// Reads the file at `path`. The read runs beside the invocations of the agent and sees its
    /// files as they are, partial writes included. A worker task copies the selected bytes into the
    /// bounded body of the response, which streams after the head is returned.
    pub async fn read_file(
        self: &Arc<Self>,
        path: CanonicalFilePath,
        selection: FileByteSelection,
    ) -> Result<FileReadResponse, FileReadError> {
        validate_file_read_path(path.as_abs_str())?;
        selection.validate()?;
        loop {
            let reads = self
                .await_resident_reads()
                .await
                .map_err(|_| FileReadError::Lifecycle)?;
            let (sender, head) = tokio::sync::oneshot::channel();
            let generation = reads.generation().clone();
            let read_path = path.clone();
            self.tasks.spawn(async move {
                crate::services::agent_filesystem::produce_file_read(
                    &generation,
                    read_path.as_abs_str(),
                    selection,
                    sender,
                )
                .await;
            });
            match head.await {
                // A residency that ended before the head leaves the read for the next residency.
                Ok(Err(FileReadError::Lifecycle)) if self.external_reads.ended(&reads) => continue,
                Ok(head) => return head,
                Err(_) => return Err(FileReadError::Lifecycle),
            }
        }
    }
    pub async fn await_ready_to_process_commands(&self) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;

        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot await readiness of a deleting worker",
            ));
        };

        if let Some(err) = instance_guard.startup_failure() {
            return Err(err.clone());
        }

        // An unloaded worker has no invocation loop that could drain a queued readiness marker,
        // and this method must not start one: the worker already reached a stopped state, which is
        // exactly the "not processing anything until the next explicit start" condition callers
        // wait for.
        if matches!(instance_guard.state(), WorkerInstance::Unloaded { .. }) {
            return Ok(());
        }

        let (sender, receiver) = oneshot::channel();

        self.queue
            .write()
            .await
            .push_back(QueuedWorkerInvocation::AwaitReadyToProcessCommands { sender });

        if let WorkerInstance::Running(running) = instance_guard.state() {
            running.sender.send(WorkerCommand::WorkAvailable).unwrap();
        };

        drop(instance_guard);

        // The marker is resolved either by the running invocation loop once it becomes idle, or
        // by the stop transition when the worker stops without draining it (see
        // `resolve_pending_readiness_awaiters_on_stop`), so this wait cannot hang on a worker
        // that suspends mid-invocation.
        receiver.await.unwrap()
    }
}

pub(crate) fn require_expected_tool_deployment_revision(
    expected: Option<DeploymentRevision>,
    actual: DeploymentRevision,
) -> Result<(), WorkerExecutorError> {
    match expected {
        Some(expected) if expected != actual => {
            Err(WorkerExecutorError::DeploymentRevisionMismatch { expected, actual })
        }
        _ => Ok(()),
    }
}

/// Refuses, when the caller asks for it, a tool that provisions files itself or through a
/// middleware in its chain. A nested tool call that the invocation makes is admitted with its own
/// activation, so only the files of this chain count.
pub(crate) fn require_no_provisioned_files(
    refuse: bool,
    activation: &golem_common::model::tool::ToolActivationSnapshot,
    tool_name: &ToolName,
) -> Result<(), WorkerExecutorError> {
    let provisions_files = !activation
        .registered_tool
        .configuration
        .provision
        .files
        .is_empty()
        || activation
            .middleware_chain
            .iter()
            .flat_map(|chain| &chain.occurrences)
            .any(|occurrence| !occurrence.provision.files.is_empty());
    if refuse && provisions_files {
        Err(WorkerExecutorError::ToolProvisionsFiles {
            tool_name: tool_name.to_string(),
        })
    } else {
        Ok(())
    }
}

/// The invocation ID is derived from the command path, so only the canonical path of a declared
/// command is accepted: an alias would give the same command a second ID.
pub(crate) fn require_canonical_command_path(
    activation: &golem_common::model::tool::ToolActivationSnapshot,
    tool_name: &ToolName,
    command_path: &[String],
) -> Result<(), WorkerExecutorError> {
    if activation
        .effective_definition()
        .canonical_command_path(command_path)
        .as_deref()
        == Some(command_path)
    {
        Ok(())
    } else {
        Err(WorkerExecutorError::invalid_request(format!(
            "command path {command_path:?} of tool '{tool_name}' does not name a declared command by its canonical names"
        )))
    }
}

pub(in crate::worker) fn into_pending_invocation_parts(
    invocation: AgentInvocation,
) -> (
    Option<InvocationId>,
    InvocationId,
    AgentInvocationPayload,
    InvocationContextStack,
    InvocationAncestors,
) {
    let semantic_idempotency_key = invocation.idempotency_key().cloned();
    let (storage_idempotency_key, payload, invocation_context, ancestors) = invocation.into_parts();
    (
        semantic_idempotency_key,
        storage_idempotency_key,
        payload,
        invocation_context,
        ancestors,
    )
}

pub(in crate::worker) fn inactive_ephemeral_agent_error() -> WorkerExecutorError {
    WorkerExecutorError::invalid_request(INACTIVE_EPHEMERAL_AGENT_ERROR)
}

/// Checks the identity of an invocation's target. A KnownFresh invocation skips the lookup of
/// an existing agent, so it is accepted only for an ephemeral instance whose ID derives from the
/// invocation's owner key: no other invocation reaches that ID.
pub(in crate::worker) fn validate_resolved_invocation_identity(
    agent_mode: AgentMode,
    environment_id: EnvironmentId,
    agent_id: &AgentId,
    keyed: bool,
    idempotency_key: &IdempotencyKey,
    freshness_disposition: InvocationFreshnessDisposition,
) -> Result<(), WorkerExecutorError> {
    if agent_mode == AgentMode::Ephemeral && keyed {
        return Err(WorkerExecutorError::invalid_request(
            "An ephemeral agent has no key: address it by ID",
        ));
    }

    if freshness_disposition == InvocationFreshnessDisposition::MayExist {
        return Ok(());
    }

    if agent_mode != AgentMode::Ephemeral {
        return Err(WorkerExecutorError::invalid_request(
            "KnownFresh can only be used for an ephemeral agent invocation",
        ));
    }

    let derived = agent_id
        .type_id()
        .map(|type_id| AgentId::ephemeral_invocation(environment_id, type_id, idempotency_key));
    if derived.as_ref() != Some(agent_id) {
        return Err(WorkerExecutorError::invalid_request(
            "KnownFresh ephemeral agent id does not match the invocation idempotency key",
        ));
    }

    Ok(())
}

impl EphemeralInvocationState {
    pub(in crate::worker) fn accept(
        &mut self,
        idempotency_key: &InvocationId,
    ) -> Result<(), WorkerExecutorError> {
        match self {
            Self::Available => {
                *self = Self::Accepted(Some(*idempotency_key));
                Ok(())
            }
            Self::Accepted(Some(accepted_key)) if accepted_key == idempotency_key => Ok(()),
            Self::Accepted(_) => Err(inactive_ephemeral_agent_error()),
        }
    }
}

pub(crate) async fn await_scalar_invocation<T>(
    invocation: impl std::future::Future<Output = Result<T, WorkerExecutorError>>,
    mut admission: tokio::sync::oneshot::Receiver<crate::worker::read_only_cache::AdmissionSignal>,
    on_admitted: impl FnOnce() -> Result<(), WorkerExecutorError>,
) -> Result<T, WorkerExecutorError> {
    use crate::worker::read_only_cache::AdmissionSignal;

    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => {
            // Polling the invocation can both publish admission and complete. Preserve
            // that admission even if its completed result is an execution failure.
            let admitted = matches!(
                admission.try_recv(),
                Ok(AdmissionSignal::Queued | AdmissionSignal::Immediate)
            );
            if admitted || result.is_ok() {
                on_admitted()?;
            }
            result
        }
        signal = &mut admission => match signal {
            Ok(AdmissionSignal::Queued | AdmissionSignal::Immediate) => {
                on_admitted()?;
                invocation.await
            }
            Ok(AdmissionSignal::Failure(error)) => Err(error),
            Ok(AdmissionSignal::Waiting) => unreachable!("waiting admission is never published"),
            Err(_) => {
                let result = invocation.await;
                if result.is_ok() {
                    on_admitted()?;
                }
                result
            }
        }
    }
}
