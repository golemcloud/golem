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

use crate::worker::*;
use golem_common::model::caller::Caller;
use golem_common::model::durable_stream::{AttachmentId, StreamInvocationId};
use golem_common::serialization::DecodeError;
use std::ops::ControlFlow;

use super::acceptance::accept_pending_invocation;
use super::ingress::EnqueueInvocationOutcome;
use super::state_actor::{InvocationAdmission, StoredAppend};

struct StreamRecoveryWake(WorkerExecutorError);

struct FailedStreamRecoveryWake {
    read_error: WorkerExecutorError,
    start_error: WorkerExecutorError,
}

impl StreamRecoveryWake {
    /// A committed append whose report did not read for a time wakes the agent, so the
    /// committed invocation runs. A read that fails for good fails the agent when it runs.
    fn after_committed_read(error: UnreadableOplog) -> Result<Self, WorkerExecutorError> {
        if error.is_transient() {
            Ok(Self(error.into()))
        } else {
            Err(error.into())
        }
    }

    fn after_start(
        self,
        start: Result<(), WorkerExecutorError>,
    ) -> ControlFlow<WorkerExecutorError, FailedStreamRecoveryWake> {
        match start {
            Ok(()) => ControlFlow::Break(self.0),
            Err(error) if RetirementReason::of_error(&error).is_some() => ControlFlow::Break(error),
            Err(start_error) => ControlFlow::Continue(FailedStreamRecoveryWake {
                read_error: self.0,
                start_error,
            }),
        }
    }
}

/// Whether a request replays the retained stream attachment. A route session is created again
/// with a fresh attempt and an expiry deadline computed at that creation, and every client of the
/// route shares it, so it ignores those and the caller's identity and matches every other part of
/// the retained acceptance, including the execution configuration. The session keeps the
/// identity of the request that started it. The creation admission checks the expiry policy. Any
/// other session start must repeat the retained attempt exactly.
///
/// When the execution configuration is the only difference, the retained configuration must be
/// readable. If it is not readable, the result is its decode error, not a mismatch.
fn retained_acceptance_matches(
    retained: &StreamSessionAttachedRecord,
    requested: &golem_common::model::durable_stream::StreamSessionAcceptance,
    attempt_id: AttemptId,
) -> Result<bool, DecodeError> {
    let (expected, same_attempt) = match &requested.route_scope {
        Some(_) => (
            golem_common::model::durable_stream::StreamSessionAcceptance {
                expiry_deadline_millis: retained.acceptance.expiry_deadline_millis,
                effective_identity: retained.acceptance.effective_identity.clone(),
                ..requested.clone()
            },
            true,
        ),
        None => (requested.clone(), retained.attempt_id == attempt_id),
    };
    if !same_attempt {
        return Ok(false);
    }
    if retained.acceptance == expected {
        return Ok(true);
    }
    if retained.acceptance
        == (golem_common::model::durable_stream::StreamSessionAcceptance {
            execution_config: retained.acceptance.execution_config.clone(),
            ..expected
        })
    {
        sessions::decode_stream_execution(&retained.acceptance.execution_config)?;
    }
    Ok(false)
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    /// Whether a request repeats the stream attachment retained at `index`, under the rule of
    /// `retained_acceptance_matches`. An unreadable retained execution configuration is a read
    /// error of the entry at `index`.
    pub(crate) fn retained_attachment_matches(
        &self,
        index: OplogIndex,
        retained: &StreamSessionAttachedRecord,
        requested: &golem_common::model::durable_stream::StreamSessionAcceptance,
        attempt_id: AttemptId,
    ) -> Result<bool, WorkerExecutorError> {
        retained_acceptance_matches(retained, requested, attempt_id)
            .map_err(|error| self.stream_execution_config_read_error(index, error))
    }

    pub(in crate::worker) async fn ensure_matching_stream_attachment(
        &self,
        requested: &StreamSessionAttachedRecord,
    ) -> Result<(), WorkerExecutorError> {
        let producer = self.durable_stream_producer().await?;
        let key =
            producer.qualify_session(&StreamRegistrationInvocation::Local(requested.session_key));
        if let Some((index, retained)) = self.retained_stream_attachment(&key).await?
            && !self.retained_attachment_matches(
                index,
                &retained,
                &requested.acceptance,
                requested.attempt_id,
            )?
        {
            return Err(WorkerExecutorError::invalid_request(
                "AttemptConflict: stream acceptance differs from the retained request",
            ));
        }
        Ok(())
    }

    pub(crate) async fn accept_queued_method(
        self: &Arc<Self>,
        invocation: AgentInvocation,
        mut acceptance: golem_common::model::durable_stream::StreamSessionAcceptance,
        attempt_id: AttemptId,
        committed: tokio::sync::oneshot::Sender<()>,
        admission: Option<Arc<InvocationAdmission>>,
    ) -> Result<(StreamSessionAttachedRecord, bool), WorkerExecutorError> {
        let admission = match admission {
            Some(admission) => admission,
            None => {
                self.state_actor
                    .begin_invocation_admission(&invocation, None)
                    .await?
            }
        };
        let worker = self.clone();
        self.tasks.finish_on_drop(tokio::spawn(async move {
            let key = Self::require_idempotency_key(&invocation)?;
            let producer = worker.durable_stream_producer().await?;
            let session_key = StreamInvocationId {
                callee_environment_id: worker.owned_agent_id.environment_id,
                callee: worker.owned_agent_id.agent_id,
                callee_fingerprint: worker.initial_worker_metadata.fingerprint,
                idempotency_key: key,
            };
            let _session = producer.session_lock(&session_key).lock_owned().await;
            let lookup = worker
                .lookup_matching_invocation_of(&invocation, acceptance.route_scope.is_some())
                .await?;
            if acceptance.public_session_id.is_empty() {
                acceptance.public_session_id = key.to_string();
            }
            let existing = worker.retained_stream_attachment(&session_key).await?;
            let (attached, replayed) = if let Some((index, attached)) = existing {
                if !worker.retained_attachment_matches(index, &attached, &acceptance, attempt_id)? {
                    return Err(WorkerExecutorError::invalid_request("AttemptConflict: stream acceptance does not match the retained request"));
                }
                (attached, true)
            } else {
                if lookup != LookupResult::New {
                    return Err(WorkerExecutorError::invalid_request("IdempotencyConflict: retained invocation has no stream attachment"));
                }
                if let AgentInvocation::AgentMethod { scope_card: Some(card), .. } = &invocation {
                    crate::services::card::validate_scope_card(worker.card_service().as_ref(), card).await?;
                }
                let mut attached = StreamSessionAttachedRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: key,
                    attachment_id: AttachmentId::primary(worker.owned_agent_id.environment_id, &worker.owned_agent_id.agent_id, &key)
                        .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?,
                    attempt_id,
                    epoch: producer.attachment_epoch_floor(),
                    pending_invocation_oplog_index: OplogIndex::NONE,
                    acceptance,
                };
                worker.schedule_stream_session_expiry(attached.acceptance.public_session_id.clone(), key,
                    attached.acceptance.expiry_deadline_millis).await?;
                match worker.enqueue_worker_invocation_admitted(invocation,
                    read_only_cache::InvocationEffect::UnknownAssumeMutating, None, Some(attached.clone()), Some(admission.clone()), true).await? {
                    EnqueueInvocationOutcome::Appended { stored: StoredAppend::Reported(index), .. } => {
                        attached.pending_invocation_oplog_index = index;
                        (attached, false)
                    }
                    EnqueueInvocationOutcome::Existing => {
                        let (_, retained) = worker.retained_stream_attachment(&session_key).await?
                            .ok_or_else(|| WorkerExecutorError::runtime("committed invocation has no stream attachment"))?;
                        (retained, true)
                    }
                    EnqueueInvocationOutcome::Appended { stored: StoredAppend::Unreported(error), .. } => {
                        drop(_session);
                        return Err(worker.resolve_committed_invocation_failure(error).await);
                    }
                }
            };
            worker.schedule_stream_session_expiry(attached.acceptance.public_session_id.clone(), key,
                attached.acceptance.expiry_deadline_millis).await?;
            let _ = committed.send(());
            drop(_session);
            // A replay of a completed invocation observes its recorded result; only pending work
            // needs a running instance, and a finished ephemeral agent must never start again.
            if matches!(
                worker.try_lookup_invocation_result(&key).await?,
                LookupResult::Pending
            ) {
                Worker::start_if_needed(worker.clone()).await?;
            }
            Ok((attached, replayed))
        })).await.map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
    }

    pub(crate) async fn queued_method_session(
        &self,
        key: InvocationId,
        epoch: u64,
        attempt: AttemptId,
    ) -> Result<StreamSession, WorkerExecutorError> {
        Ok(self
            .queued_method_session_with_projection(key, epoch, attempt)
            .await?
            .0)
    }

    /// Opens the session of a queued method together with the projection admission it retains.
    async fn queued_method_session_with_projection(
        &self,
        key: InvocationId,
        epoch: u64,
        attempt: AttemptId,
    ) -> Result<(StreamSession, Arc<SessionProjectionLease>), WorkerExecutorError> {
        let projection_lease = self
            .durable_stream_producer
            .retain_projection()
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        let response_lease = if self.agent_mode() == AgentMode::Ephemeral {
            Some(
                self.durable_stream_producer
                    .retain_response()
                    .map_err(|error| {
                        error.into_worker_executor_error(WorkerExecutorError::runtime)
                    })?,
            )
        } else {
            None
        };
        let producer = self.durable_stream_producer().await?;
        // A revert or a takeover can advance the attachment past the retained record, so the
        // session reports the current epoch that a resume must name.
        let epoch = self
            .oplog
            .raw_durable_stream_session_status(
                &producer.qualify_session(&StreamRegistrationInvocation::Local(key)),
            )
            .await
            .status
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            .and_then(|status| status.attachment_epoch)
            .unwrap_or(epoch);
        let session = StreamSession::open(
            producer,
            self.oplog.clone(),
            StreamRegistrationInvocation::Local(key),
            std::iter::empty(),
        )
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
        .with_attachment(epoch, attempt)
        .with_response_lease(response_lease)
        .with_projection_lease(Some(projection_lease.clone()));
        Ok((session, projection_lease))
    }

    pub(crate) async fn resume_queued_method(
        self: &Arc<Self>,
        attempt: &ResumeAttemptDescriptor,
    ) -> Result<Option<QueuedResume>, WorkerExecutorError> {
        let producer = self.durable_stream_producer().await?;
        let worker = self.clone();
        let attempt = attempt.clone();
        let memory = golem_common::serialization::serialize(&attempt)
            .map_err(WorkerExecutorError::runtime)?
            .len();
        producer
            .run_admitted(None, memory, true, move |producer, admission| async move {
                Ok::<_, crate::durable_host::durable_stream::SessionError>(
                    worker
                        .resume_queued_method_owned(&attempt, producer, &admission)
                        .await,
                )
            })
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
    }

    async fn resume_queued_method_owned(
        &self,
        attempt: &ResumeAttemptDescriptor,
        producer: Arc<crate::durable_host::durable_stream::DurableStreamStore>,
        admission: &Arc<crate::durable_host::durable_stream::StreamWriteAdmission>,
    ) -> Result<Option<QueuedResume>, WorkerExecutorError> {
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }
        let session_guard = producer
            .session_lock(&attempt.session_key)
            .lock_owned()
            .await;
        let instance_guard = self.lock_non_stopping_worker().await;
        instance_guard
            .ensure_not_deleting()
            .map_err(|_| WorkerExecutorError::invalid_request("Cannot resume a deleting worker"))?;
        let records = self
            .stream_session_records(&attempt.session_key, Some(attempt.attempt_id))
            .await?
            .records;
        if records
            .iter()
            .any(|(_, record)| matches!(record, StreamSessionRecord::Prepared(_)))
        {
            return Ok(None);
        }
        let attached = records.iter().find_map(|(_, record)| {
            if let StreamSessionRecord::Attached(record) = record {
                Some(record.clone())
            } else {
                None
            }
        });
        let Some(attached) = attached else {
            return Ok(None);
        };
        if attempt.expected_callee_fingerprint != self.initial_worker_metadata.fingerprint
            || attached.attachment_id != attempt.attachment_id
        {
            return Err(WorkerExecutorError::invalid_request(
                "IncarnationMismatch: resume does not identify the persisted callee attachment",
            ));
        }
        if attached.acceptance.effective_identity != attempt.effective_identity {
            return Err(WorkerExecutorError::invalid_request(
                "Unauthorized: resume identity differs from the pinned caller and grant",
            ));
        }
        if attached.attempt_id == attempt.attempt_id {
            return Err(WorkerExecutorError::invalid_request(
                "AttemptConflict: Start attempt cannot be reused for resume",
            ));
        }
        if !attempt.cursors.is_empty() {
            return Err(WorkerExecutorError::invalid_request(
                "queued invocation has no output cursors",
            ));
        }
        for (_, record) in &records {
            if let StreamSessionRecord::ResumeAttempt(record) = record
                && record.attempt.attempt_id == attempt.attempt_id
            {
                if &record.attempt != attempt {
                    return Err(WorkerExecutorError::invalid_request(
                        "AttemptConflict: retained resume attempt differs",
                    ));
                }
                let (streams, projection) = self
                    .queued_method_session_with_projection(
                        attempt.session_key.idempotency_key,
                        record.accepted_epoch,
                        attempt.attempt_id,
                    )
                    .await?;
                return Ok(Some(QueuedResume {
                    attached,
                    epoch: streams.attachment_epoch(),
                    streams,
                    projection,
                }));
            }
        }
        let epoch = attempt.expected_epoch.checked_add(1).ok_or_else(|| {
            WorkerExecutorError::invalid_request("ResourceExhausted: attachment epoch cannot wrap")
        })?;
        let (streams, projection) = self
            .queued_method_session_with_projection(
                attempt.session_key.idempotency_key,
                attempt.expected_epoch,
                attempt.attempt_id,
            )
            .await?;
        streams
            .commit_resume_attempt_locked(
                StreamSessionResumeAttemptRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: attempt.session_key.idempotency_key,
                    attempt: attempt.clone(),
                    accepted_epoch: epoch,
                },
                session_guard,
                admission,
            )
            .await
            .map_err(|error| {
                error.into_worker_executor_error(WorkerExecutorError::invalid_request)
            })?;
        Ok(Some(QueuedResume {
            attached,
            epoch,
            streams: streams.with_attachment(epoch, attempt.attempt_id),
            projection,
        }))
    }

    pub(crate) async fn wait_method_session_ready(
        self: Arc<Self>,
        key: InvocationId,
    ) -> Result<(StreamSessionPreparedRecord, StreamSession), WorkerExecutorError> {
        let producer = self.durable_stream_producer().await?;
        let mut events = self.events().subscribe();
        loop {
            let changed = producer.session_records_changed().notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self
                .durable_stream_session_status(&key)
                .await?
                .is_some_and(|status| status.expired || status.cancellation_requested)
            {
                return Err(WorkerExecutorError::invalid_request(
                    "stream session was cancelled or expired",
                ));
            }
            if let Some((prepared, streams)) = self.native_tool_session(&key).await? {
                let status = self
                    .durable_stream_session_status(&key)
                    .await?
                    .ok_or_else(|| {
                        WorkerExecutorError::runtime("ready session has no attachment status")
                    })?;
                let (graph, elements) =
                    crate::grpc::resumed_input_schema(&prepared).map_err(|error| {
                        match status.first_prepared {
                            Some(index) => error.at(index).into(),
                            None => WorkerExecutorError::from(error),
                        }
                    })?;
                let streams = streams
                    .with_attachment(
                        status.attachment_epoch.unwrap_or_default(),
                        status
                            .attachment_attempt_id
                            .unwrap_or(prepared.attempt.attempt_id),
                    )
                    .with_input_schema(
                        Arc::new(graph),
                        prepared.attempt.invocation.target_component_revision,
                        elements,
                    );
                return Ok((prepared, streams));
            }
            match self.try_lookup_invocation_result(&key).await? {
                LookupResult::Complete(Err(error)) => return Err(error),
                LookupResult::Complete(Ok(_)) | LookupResult::Interrupted => {
                    return Err(WorkerExecutorError::runtime(
                        "queued session ended before preparation",
                    ));
                }
                _ => {}
            }
            tokio::select! {
                _ = &mut changed => {},
                _ = events.wait_for(|_| Some(())) => {},
                _ = self.owner_retirement_requested.cancelled() => return Err(self.retirement_error()),
            }
        }
    }

    /// The acceptance entry of `invocation`, before its acceptance hook
    /// (`accept_streaming_invocation`).
    pub(in crate::worker) async fn pending_streaming_invocation_entry(
        &self,
        invocation: AgentInvocation,
    ) -> Result<OplogEntry, WorkerExecutorError> {
        self.accept_ephemeral_invocation(&invocation)?;
        let (idempotency_key, invocation_payload, invocation_context, ancestors) =
            invocation.into_parts();
        let invocation_context = invocation_context
            .limit_depth(self.deps.config().limits.max_invocation_context_stack_depth);
        let (operation, payload) = self
            .oplog
            .upload_request(invocation_payload)
            .await
            .map_err(|error| {
                WorkerExecutorError::invalid_request(format!(
                    "Failed to upload invocation payload: {error}"
                ))
            })?;
        let invocation_context_spans = invocation_context.to_oplog_data();
        Ok(OplogEntry::pending_agent_invocation(
            None,
            idempotency_key,
            Box::new(operation),
            payload,
            invocation_context.trace_id,
            invocation_context.trace_states,
            invocation_context_spans,
            Box::new(ancestors),
            true,
            None,
        ))
    }

    /// Runs the acceptance hook for `entry`, the acceptance entry of a streaming invocation that
    /// `caller` started. The caller has decided under the lifecycle lock that the invocation is
    /// new, and writes the entry next.
    fn accept_streaming_invocation(
        &self,
        caller: Option<&Caller>,
        entry: &mut OplogEntry,
    ) -> Result<(), WorkerExecutorError> {
        accept_pending_invocation(
            &self.deps,
            &self.owned_agent_id,
            self.initial_worker_metadata.fingerprint,
            caller,
            entry,
        )
    }

    /// Accepts a durable streaming invocation with metering and attempt reporting.
    pub async fn accept_durable_streaming_invocation(
        self: &Arc<Self>,
        request: DurableStreamingInvocationRequest,
    ) -> Result<DurableStreamingInvocationAcceptance, WorkerExecutorError> {
        self.accept_durable_streaming_invocation_admitted(request, None)
            .await
    }

    pub async fn accept_durable_streaming_invocation_admitted(
        self: &Arc<Self>,
        request: DurableStreamingInvocationRequest,
        invocation_admission: Option<Arc<InvocationAdmission>>,
    ) -> Result<DurableStreamingInvocationAcceptance, WorkerExecutorError> {
        let worker = self.clone();
        let result = self
            .tasks
            .finish_on_drop(tokio::spawn(async move {
                worker
                    .accept_durable_streaming_invocation_unmetered(
                        request,
                        DurableStreamingAcceptanceMatch::ExactAttempt,
                        None,
                        invocation_admission,
                    )
                    .await
            }))
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        match &result {
            Ok(acceptance) => crate::metrics::durable_stream::record_attempt(
                "start",
                if acceptance.replayed {
                    "replayed"
                } else {
                    "accepted"
                },
                (!acceptance.replayed).then_some(1),
            ),
            Err(error) => crate::metrics::durable_stream::record_attempt(
                "start",
                durable_stream_attempt_error_outcome(error),
                None,
            ),
        }
        result
    }
    /// Accepts a stream-slot invocation that has already been metered by its transport.
    pub async fn accept_durable_stream_slot_invocation(
        self: &Arc<Self>,
        request: DurableStreamingInvocationRequest,
        creation_admission: durable_stream_slots::StreamSessionCreationAdmission,
    ) -> Result<DurableStreamingInvocationAcceptance, WorkerExecutorError> {
        self.accept_durable_streaming_invocation_unmetered(
            request,
            DurableStreamingAcceptanceMatch::StreamSlotSession,
            Some(creation_admission),
            None,
        )
        .await
    }
    pub(in crate::worker) async fn accept_durable_streaming_invocation_unmetered(
        self: &Arc<Self>,
        request: DurableStreamingInvocationRequest,
        acceptance_match: DurableStreamingAcceptanceMatch,
        creation_admission: Option<durable_stream_slots::StreamSessionCreationAdmission>,
        invocation_admission: Option<Arc<InvocationAdmission>>,
    ) -> Result<DurableStreamingInvocationAcceptance, WorkerExecutorError> {
        let invocation_admission = match invocation_admission {
            Some(admission) => admission,
            None => {
                self.state_actor
                    .begin_invocation_admission(&request.invocation, None)
                    .await?
            }
        };
        let producer = self.durable_stream_producer().await?;
        let instance_guard = self.lock_non_stopping_worker_owned().await;
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }
        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot invoke a deleting worker",
            ));
        }
        let worker = self.clone();
        tokio::spawn(async move {
            let result = worker
                .accept_durable_streaming_invocation_owned(
                    request,
                    acceptance_match,
                    producer,
                    instance_guard,
                    creation_admission
                        .as_ref()
                        .map(|admission| admission.route_scope.clone()),
                    invocation_admission,
                )
                .await;
            drop(creation_admission);
            result
        })
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
    }
    pub(in crate::worker) async fn accept_durable_streaming_invocation_owned(
        self: &Arc<Self>,
        request: DurableStreamingInvocationRequest,
        acceptance_match: DurableStreamingAcceptanceMatch,
        producer: Arc<DurableStreamStore>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        route_scope: Option<String>,
        invocation_admission: Arc<InvocationAdmission>,
    ) -> Result<DurableStreamingInvocationAcceptance, WorkerExecutorError> {
        // The lifecycle guard excludes cancellation and reservation until acceptance commits.
        // Revalidate after acquiring it, since either decision may have won while it was queued.
        self.state_actor
            .validate_invocation_admission(invocation_admission.clone())
            .await?;
        let projection_lease = self
            .durable_stream_producer
            .retain_projection()
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        let response_lease = if self.agent_mode() == AgentMode::Ephemeral {
            Some(
                self.durable_stream_producer
                    .retain_response()
                    .map_err(|error| {
                        error.into_worker_executor_error(WorkerExecutorError::runtime)
                    })?,
            )
        } else {
            None
        };
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }
        let session_key = request.attempt.session_key.clone();
        let records = self
            .stream_session_records(&session_key, None)
            .await?
            .records;
        let status = self
            .oplog
            .raw_durable_stream_session_status(&session_key)
            .await
            .status
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        let initial_epoch = match records.iter().find_map(|(_, record)| match record {
            StreamSessionRecord::Attached(attached) => Some(attached.epoch),
            _ => None,
        }) {
            Some(epoch) => status
                .as_ref()
                .and_then(|status| status.attachment_epoch)
                .unwrap_or(epoch),
            None => producer.attachment_epoch_floor(),
        };
        let mut prepared_records = records.iter().filter_map(|(index, record)| match record {
            StreamSessionRecord::Prepared(prepared) => Some((*index, prepared.clone())),
            _ => None,
        });
        let existing_prepared = prepared_records.next();
        if existing_prepared.is_some() && prepared_records.next().is_some() {
            return Err(WorkerExecutorError::runtime(
                "durable Stream Session contains multiple Prepared records",
            ));
        }
        if existing_prepared
            .as_ref()
            .is_some_and(|(_, prepared)| prepared.route_scope != route_scope)
        {
            return Err(WorkerExecutorError::invalid_request(
                "IdempotencyConflict: the durable stream session belongs to a different route",
            ));
        }
        // Preparation can finish before another start commits the session. The descriptor
        // does not carry the overlay, so compare it against the accepted request under the lock.
        if existing_prepared.is_some()
            && let AgentInvocation::ExternalTool { env_overlay, .. } = &request.invocation
            && let Some(AgentInvocationPayload::ExternalTool {
                env_overlay: accepted,
                ..
            }) = self
                .accepted_invocation_payload(&session_key.idempotency_key)
                .await?
            && accepted != *env_overlay
        {
            return Err(WorkerExecutorError::invalid_request(
                "IdempotencyConflict: the invocation key is already bound to a different environment overlay",
            ));
        }
        if existing_prepared.is_none()
            && let Some(error) = instance_guard.startup_failure()
        {
            return Err(error.clone());
        }
        let roles = request
            .registrations
            .iter()
            .map(|(id, registration)| {
                registration
                    .session_mapping
                    .as_ref()
                    .map(|mapping| (*id, mapping.role))
                    .ok_or_else(|| {
                        WorkerExecutorError::invalid_request(
                            "session registration has no stream role",
                        )
                    })
            })
            .collect::<Result<HashMap<_, _>, _>>()?;
        let caller = request.invocation.caller().cloned();
        let mut invocation = Some(request.invocation);
        let mut acceptance_committed = Some(request.acceptance_committed);
        let mut attached_during_prepare = false;
        let mut joined_origin = false;
        if !request.registrations.is_empty() && !request.foreign_mappings.is_empty() {
            return Err(WorkerExecutorError::invalid_request(
                "durable invocation inputs cannot mix inline and agent-hosted stream mappings",
            ));
        }
        let foreign_mappings = request.foreign_mappings.clone();
        for mapping in &foreign_mappings {
            if producer.owns_handle_identity(&mapping.handle) {
                producer
                    .validate_handle(&mapping.handle)
                    .await
                    .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
            }
        }
        let expiry_publication_guard = if existing_prepared.is_none() {
            let guard = producer.session_lock(&session_key).lock_owned().await;
            self.schedule_stream_session_expiry(
                request.public_session_id.clone(),
                session_key.idempotency_key,
                request.expiry_deadline_millis,
            )
            .await?;
            Some(guard)
        } else {
            None
        };

        let prepared = if let Some((prepared_index, prepared)) = existing_prepared {
            let mut requested_attempt = request.attempt.clone();
            let requested_handles = if foreign_mappings.is_empty() {
                let mut handles = Vec::with_capacity(request.registrations.len());
                for (_, registration) in &request.registrations {
                    handles.push(
                        producer
                            .validate_registration(registration)
                            .await
                            .map_err(|error| match error {
                                StreamStoreError::RegistrationDivergence => {
                                    WorkerExecutorError::invalid_request(
                                        "IdempotencyConflict: persisted durable stream registration does not match the invocation descriptor",
                                    )
                                }
                                error => SessionError::from(error)
                                    .into_worker_executor_error(WorkerExecutorError::runtime),
                            })?,
                    );
                }
                handles
            } else {
                foreign_mappings
                    .iter()
                    .map(|mapping| mapping.handle.clone())
                    .collect()
            };
            requested_attempt.invocation.stream_handles = if foreign_mappings.is_empty() {
                request
                    .registrations
                    .iter()
                    .zip(&requested_handles)
                    .filter(|((id, _), _)| roles[id].direction() == SessionStreamRole::Input)
                    .map(|(_, handle)| handle.clone())
                    .collect()
            } else {
                requested_handles.clone()
            };
            joined_origin = matches!(
                acceptance_match,
                DurableStreamingAcceptanceMatch::ExactAttempt
            ) && request.registrations.is_empty()
                && (!stream_attempt_matches(&prepared.attempt, &requested_attempt)
                    || prepared.attempt.invocation.stream_handles
                        != requested_attempt.invocation.stream_handles)
                && same_origin_stream_invocation(&prepared.attempt, &requested_attempt)
                    .map_err(|error| self.stream_origin_read_error(prepared_index, error))?
                && prepared.stream_mappings.len() == foreign_mappings.len()
                && prepared
                    .stream_mappings
                    .iter()
                    .zip(&foreign_mappings)
                    .all(|(a, b)| {
                        a.transport_stream_id == b.transport_stream_id && a.role == b.role
                    });
            let descriptor_matches = match acceptance_match {
                DurableStreamingAcceptanceMatch::ExactAttempt => {
                    persisted_stream_descriptor_matches(
                        &prepared.attempt.invocation,
                        &requested_attempt.invocation,
                    )
                }
                DurableStreamingAcceptanceMatch::StreamSlotSession => true,
            };
            if !descriptor_matches && !joined_origin {
                self.validate_retained_stream_descriptor_config(
                    prepared_index,
                    &prepared.attempt.invocation,
                    &requested_attempt.invocation,
                )?;
                return Err(WorkerExecutorError::invalid_request(
                    "IdempotencyConflict: the invocation key is already bound to a different durable stream descriptor",
                ));
            }
            match acceptance_match {
                DurableStreamingAcceptanceMatch::ExactAttempt
                    if !joined_origin
                        && (prepared.attempt.attempt_id != request.attempt.attempt_id
                            || !stream_attempt_matches(&prepared.attempt, &requested_attempt)) =>
                {
                    return Err(WorkerExecutorError::invalid_request(
                        "AttemptConflict: the durable session start attempt does not exactly match the persisted attempt",
                    ));
                }
                DurableStreamingAcceptanceMatch::StreamSlotSession
                    if !stream_slot_session_matches(&prepared.attempt, &requested_attempt) =>
                {
                    return Err(WorkerExecutorError::invalid_request(
                        "IdempotencyConflict: the invocation key is already bound to a different durable stream invocation",
                    ));
                }
                _ => {}
            }
            let requested_mappings = if foreign_mappings.is_empty() {
                let mut bindings = Vec::with_capacity(requested_handles.len());
                for ((transport_stream_id, _), handle) in
                    request.registrations.iter().zip(&requested_handles)
                {
                    bindings.push(
                        producer
                            .local_binding(*transport_stream_id, handle, roles[transport_stream_id])
                            .await
                            .map_err(|error| {
                                error.into_worker_executor_error(WorkerExecutorError::runtime)
                            })?,
                    );
                }
                bindings
            } else {
                foreign_mappings
                    .iter()
                    .map(StreamBindingRecord::foreign)
                    .collect()
            };
            if prepared.stream_mappings != requested_mappings && !joined_origin {
                return Err(WorkerExecutorError::invalid_request(
                    "AttemptConflict: the durable session stream mappings do not exactly match the persisted attempt",
                ));
            }
            prepared
        } else if !foreign_mappings.is_empty() {
            let mut attempt = request.attempt.clone();
            attempt.invocation.stream_handles = foreign_mappings
                .iter()
                .map(|mapping| mapping.handle.clone())
                .collect();
            let prepared = StreamSessionPreparedRecord {
                format_version: 1,
                session_key: session_key.idempotency_key,
                public_session_id: request.public_session_id.clone(),
                route_scope: route_scope.clone(),
                expiry_policy: request.expiry_policy,
                expiry_deadline_millis: request.expiry_deadline_millis,
                attempt,
                stream_mappings: foreign_mappings
                    .iter()
                    .map(StreamBindingRecord::foreign)
                    .collect(),
            };
            let streams = StreamSession::new(
                producer.clone(),
                self.oplog.clone(),
                StreamRegistrationInvocation::Local(session_key.idempotency_key),
                std::iter::empty(),
            );
            let topologies = foreign_mappings
                .iter()
                .filter(|mapping| !producer.owns_handle_identity(&mapping.handle))
                .map(|mapping| {
                    Ok(
                        golem_common::model::durable_stream::StreamTopologyPreparedRecord {
                            format_version: DURABLE_STREAM_FORMAT_VERSION,
                            session_key: session_key.clone(),
                            attachment: streams
                                .attachment_key(&mapping.handle, initial_epoch)
                                .map_err(|error| {
                                    error.into_worker_executor_error(WorkerExecutorError::runtime)
                                })?,
                            mapping: mapping.clone(),
                        },
                    )
                })
                .collect::<Result<Vec<_>, WorkerExecutorError>>()?;
            let pending = self
                .pending_streaming_invocation_entry(
                    invocation
                        .take()
                        .expect("fresh durable session has an invocation"),
                )
                .await?;
            let prepared = producer
                .prepare_session(
                    None,
                    Vec::new(),
                    topologies,
                    pending,
                    {
                        let (worker, caller) = (self.clone(), caller.clone());
                        move |entry| worker.accept_streaming_invocation(caller.as_ref(), entry)
                    },
                    acceptance_committed
                        .take()
                        .expect("fresh durable session has a commit notification"),
                    move |_| prepared,
                )
                .await
                .map_err(|error| {
                    error.into_worker_executor_error(WorkerExecutorError::invalid_request)
                })?;
            attached_during_prepare = true;
            prepared
        } else {
            let pending = self
                .pending_streaming_invocation_entry(
                    invocation
                        .take()
                        .expect("fresh durable session has an invocation"),
                )
                .await?;
            let attempt = request.attempt.clone();
            let local_session_key = session_key.idempotency_key;
            let public_session_id = request.public_session_id.clone();
            let expiry_policy = request.expiry_policy;
            let expiry_deadline_millis = request.expiry_deadline_millis;
            let prepared = producer
                .prepare_session(
                    None,
                    request.registrations.clone(),
                    Vec::new(),
                    pending,
                    {
                        let (worker, caller) = (self.clone(), caller.clone());
                        move |entry| worker.accept_streaming_invocation(caller.as_ref(), entry)
                    },
                    acceptance_committed
                        .take()
                        .expect("fresh durable session has a commit notification"),
                    move |bindings| StreamSessionPreparedRecord {
                        format_version: 1,
                        public_session_id,
                        route_scope,
                        session_key: local_session_key,
                        expiry_policy,
                        expiry_deadline_millis,
                        stream_mappings: bindings,
                        attempt,
                    },
                )
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
            attached_during_prepare = true;
            prepared
        };
        drop(expiry_publication_guard);

        let mut attached_records = records.iter().filter_map(|(_, record)| match record {
            StreamSessionRecord::Attached(attached) => Some(attached),
            _ => None,
        });
        let attached = attached_records.next();
        if attached.is_some() && attached_records.next().is_some() {
            return Err(WorkerExecutorError::runtime(
                "durable Stream Session contains multiple Attached records",
            ));
        }
        if let Some(attached) = attached
            && (attached.session_key != prepared.session_key
                || attached.attachment_id != prepared.attempt.attachment_id
                || attached.attempt_id != prepared.attempt.attempt_id
                || attached.epoch == 0
                || !status.as_ref().is_some_and(|status| {
                    status.lifecycle_error.is_none()
                        && status.session_key == Some(prepared.attempt.session_key.idempotency_key)
                        && status.validated_initial_pending_invocation
                            == Some(attached.pending_invocation_oplog_index)
                }))
        {
            return Err(WorkerExecutorError::runtime(
                "durable Attached record does not exactly identify its Prepared attempt and pending invocation",
            ));
        }
        let already_attached = attached.is_some();
        let current_attempt = status.as_ref().is_some_and(|status| {
            status.attachment_attached == Some(true)
                && status.attachment_epoch == Some(initial_epoch)
                && status.attachment_attempt_id == Some(prepared.attempt.attempt_id)
        });
        let retained_acceptance = already_attached;
        if joined_origin && !retained_acceptance {
            return Err(WorkerExecutorError::runtime(
                "cannot join a streaming invocation without its retained pending invocation",
            ));
        }

        let persisted_foreign_bindings = if (retained_acceptance && !current_attempt)
            || joined_origin
            || foreign_mappings.is_empty()
            || records
                .iter()
                .any(|(_, record)| matches!(record, StreamSessionRecord::Finished(_)))
        {
            &[][..]
        } else {
            prepared.stream_mappings.as_slice()
        };
        let streams = StreamSession::open(
            producer.clone(),
            self.oplog.clone(),
            StreamRegistrationInvocation::Local(session_key.idempotency_key),
            prepared.stream_mappings.iter().cloned(),
        )
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
        .with_attachment(initial_epoch, prepared.attempt.attempt_id)
        .with_rpc(self.rpc())
        .with_consumer_journal(self.durable_stream_consumer_journal())
        .with_auth_ctx(self.durable_stream_consumer_auth_ctx()?)
        .with_input_schema(
            request.input_schema,
            prepared.attempt.invocation.target_component_revision,
            request.input_element_types,
        )
        .with_response_lease(response_lease)
        .with_projection_lease(Some(projection_lease));
        let persisted_foreign_mappings = producer
            .materialize_bindings(persisted_foreign_bindings)
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            .into_iter()
            .filter(|mapping| !producer.owns_handle_identity(&mapping.handle))
            .collect::<Vec<_>>();
        for mapping in &persisted_foreign_mappings {
            if streams
                .has_journaled_consumer_terminal(mapping)
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            {
                continue;
            }
            streams
                .prepare_foreign_mapping(mapping.clone(), initial_epoch)
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        }
        if !retained_acceptance && !attached_during_prepare {
            let mut pending = self
                .pending_streaming_invocation_entry(
                    invocation
                        .take()
                        .expect("unattached durable session has an invocation"),
                )
                .await?;
            let attached_attempt = prepared.attempt.clone();
            let attached_acceptance = prepared.acceptance();
            if let Err(refused) = self.accept_streaming_invocation(caller.as_ref(), &mut pending) {
                self.oplog
                    .delete_unappended_payload(&self.owned_agent_id.agent_id, pending)
                    .await;
                return Err(refused);
            }
            self.oplog
                .add_pair(
                    pending,
                    Box::new(move |pending_invocation_oplog_index| {
                        let record = StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                            format_version: 1,
                            session_key: attached_attempt.session_key.idempotency_key,
                            attachment_id: attached_attempt.attachment_id,
                            attempt_id: attached_attempt.attempt_id,
                            epoch: initial_epoch,
                            pending_invocation_oplog_index,
                            acceptance: attached_acceptance,
                        });
                        let summary = DurableStreamEventSummary::session(&record);
                        OplogEntry::stream_session(
                            None,
                            OplogPayload::Inline(Box::new(record)),
                            summary,
                        )
                    }),
                )
                .await?;
            streams
                .commit_consumer_journal()
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        }
        for mapping in &persisted_foreign_mappings {
            if streams
                .has_journaled_consumer_terminal(mapping)
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            {
                continue;
            }
            let mut retry_delay = Duration::from_millis(10);
            // Leave this guard before recovering from unreadable history. Retry ordinary
            // activation errors while the owner still has authority.
            loop {
                if self.owner_retirement_requested.is_cancelled() {
                    return Err(self.retirement_error());
                }
                producer.ensure_healthy().map_err(|error| {
                    error.into_worker_executor_error(WorkerExecutorError::runtime)
                })?;
                match streams
                    .activate_foreign_mapping(mapping.clone(), initial_epoch)
                    .await
                {
                    Ok(()) => break,
                    // A refusal is permanent. Retrying it would hold the worker lifecycle lock
                    // forever, and the retirement that has to take that lock could never stop the
                    // agent.
                    Err(error @ (SessionError::Fenced(_) | SessionError::Unreadable(_))) => {
                        return Err(error.into_worker_executor_error(WorkerExecutorError::runtime));
                    }
                    Err(error) => {
                        warn!(
                            session = %prepared.attempt.session_key.idempotency_key,
                            stream = %mapping.handle.stream_id,
                            %error,
                            "retrying durable foreign topology activation after attachment commit"
                        );
                        tokio::time::sleep(retry_delay).await;
                        retry_delay = (retry_delay * 2).min(Duration::from_secs(1));
                    }
                }
            }
        }
        if retained_acceptance {
            let _ = acceptance_committed
                .take()
                .expect("persisted durable session has a commit notification")
                .send(());
        } else if !attached_during_prepare {
            // Refused, the invocation is not accepted: the dropped notification tells the waiter
            // nothing was committed, and the error keeps `Accepted` from being sent.
            self.state_actor
                .commit_and_update_state_notifying(
                    CommitLevel::Always,
                    state_actor::CommitReceipt::Plain(
                        acceptance_committed
                            .take()
                            .expect("legacy durable session has a commit notification"),
                    ),
                )
                .await
                .map_err(|refusal| self.refused_by(refusal))?;
        }
        if !retained_acceptance && let WorkerInstance::Running(running) = instance_guard.state() {
            running.sender.send(WorkerCommand::WorkAvailable).unwrap();
        }
        drop(instance_guard);
        // The instance guard is dropped and a local RPC caller holds no task-scope bind, so a
        // deletion may already have stopped the state actor.
        if matches!(
            self.try_lookup_invocation_result(&prepared.attempt.session_key.idempotency_key)
                .await?,
            LookupResult::Pending
        ) {
            Worker::start_if_needed(self.clone()).await?;
        }
        Ok(DurableStreamingInvocationAcceptance {
            prepared,
            streams,
            replayed: retained_acceptance,
            joined_origin_observer: joined_origin,
        })
    }

    pub(super) async fn resolve_committed_invocation_failure(
        self: &Arc<Self>,
        error: UnreadableOplog,
    ) -> WorkerExecutorError {
        let wake = match StreamRecoveryWake::after_committed_read(error) {
            Ok(wake) => wake,
            Err(refusal) => return refusal,
        };

        // The owned admission task runs this wake even if its waiter is gone.
        let start = Worker::start_if_needed(self.clone()).await.map(|_| ());
        let failure = match wake.after_start(start) {
            ControlFlow::Continue(failure) => failure,
            ControlFlow::Break(refusal) => return refusal,
        };
        warn!(
            agent_id = %self.agent_id(),
            error = %failure.start_error,
            "Failed to wake a committed invocation after a history read error"
        );
        failure.read_error
    }

    /// Resumes or takes over an existing durable streaming invocation.
    pub async fn resume_durable_streaming_invocation(
        self: &Arc<Self>,
        attempt: ResumeAttemptDescriptor,
    ) -> Result<DurableStreamingResumeAcceptance, WorkerExecutorError> {
        let projection_lease = self
            .durable_stream_producer
            .retain_projection()
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        self.resume_durable_streaming_invocation_with_projection(attempt, projection_lease)
            .await
    }

    pub async fn resume_durable_streaming_invocation_with_projection(
        self: &Arc<Self>,
        attempt: ResumeAttemptDescriptor,
        projection_lease: Arc<super::SessionProjectionLease>,
    ) -> Result<DurableStreamingResumeAcceptance, WorkerExecutorError> {
        let operation = match attempt.operation {
            golem_common::model::durable_stream::StreamResumeOperation::Resume => "resume",
            golem_common::model::durable_stream::StreamResumeOperation::Takeover => "takeover",
        };
        let response_lease = if self.agent_mode() == AgentMode::Ephemeral {
            Some(
                self.durable_stream_producer
                    .retain_response()
                    .map_err(|error| {
                        error.into_worker_executor_error(WorkerExecutorError::runtime)
                    })?,
            )
        } else {
            None
        };
        let result = self
            .resume_durable_streaming_invocation_unmetered(attempt)
            .await
            .map(|mut acceptance| {
                acceptance.streams = acceptance
                    .streams
                    .with_response_lease(response_lease)
                    .with_projection_lease(Some(projection_lease));
                acceptance
            });
        match &result {
            Ok(acceptance) => crate::metrics::durable_stream::record_attempt(
                operation,
                if acceptance.replayed {
                    "replayed"
                } else {
                    "accepted"
                },
                (!acceptance.replayed).then_some(acceptance.epoch),
            ),
            Err(error) => crate::metrics::durable_stream::record_attempt(
                operation,
                durable_stream_attempt_error_outcome(error),
                None,
            ),
        }
        result
    }
    pub(in crate::worker) async fn resume_durable_streaming_invocation_unmetered(
        self: &Arc<Self>,
        attempt: ResumeAttemptDescriptor,
    ) -> Result<DurableStreamingResumeAcceptance, WorkerExecutorError> {
        let producer = self.durable_stream_producer().await?;
        let worker = self.clone();
        let memory = golem_common::serialization::serialize(&attempt)
            .map_err(WorkerExecutorError::runtime)?
            .len();
        let acceptance = producer
            .run_admitted(None, memory, true, move |producer, admission| async move {
                Ok::<_, crate::durable_host::durable_stream::SessionError>(
                    worker
                        .resume_durable_streaming_invocation_owned(attempt, producer, &admission)
                        .await,
                )
            })
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))??;
        if !acceptance.replayed || acceptance.streams.ensure_current_attachment().await.is_ok() {
            for mapping in &acceptance.mappings {
                if !producer.owns_handle_identity(&mapping.handle) {
                    if mapping.role.direction() == SessionStreamRole::Input
                        && acceptance
                            .streams
                            .has_journaled_consumer_terminal(mapping)
                            .await
                            .map_err(|error| {
                                error.into_worker_executor_error(WorkerExecutorError::runtime)
                            })?
                    {
                        continue;
                    }
                    acceptance
                        .streams
                        .prepare_foreign_mapping(mapping.clone(), acceptance.epoch)
                        .await
                        .map_err(|error| {
                            error.into_worker_executor_error(WorkerExecutorError::runtime)
                        })?;
                    acceptance
                        .streams
                        .activate_foreign_mapping(mapping.clone(), acceptance.epoch)
                        .await
                        .map_err(|error| {
                            error.into_worker_executor_error(WorkerExecutorError::runtime)
                        })?;
                }
            }
        }
        Ok(acceptance)
    }

    async fn resume_durable_streaming_invocation_owned(
        self: &Arc<Self>,
        attempt: ResumeAttemptDescriptor,
        producer: Arc<crate::durable_host::durable_stream::DurableStreamStore>,
        admission: &Arc<crate::durable_host::durable_stream::StreamWriteAdmission>,
    ) -> Result<DurableStreamingResumeAcceptance, WorkerExecutorError> {
        {
            let instance = self.lock_non_stopping_worker().await;
            if instance.ensure_not_deleting().is_err() {
                return Err(WorkerExecutorError::invalid_request(
                    "Cannot resume a deleting worker",
                ));
            }
            if let Some(error) = instance.startup_failure() {
                return Err(error.clone());
            }
        }
        let session_guard = producer
            .session_lock(&attempt.session_key)
            .lock_owned()
            .await;
        let instance_guard = self.lock_non_stopping_worker().await;
        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot resume a deleting worker",
            ));
        }
        if let Some(error) = instance_guard.startup_failure() {
            return Err(error.clone());
        }

        let sessions::RetainedStreamSessionRecords {
            records,
            acceptance_mappings,
        } = self
            .stream_session_records(&attempt.session_key, Some(attempt.attempt_id))
            .await?;
        let (prepared_index, prepared) = records
            .iter()
            .find_map(|(index, record)| match record {
                StreamSessionRecord::Prepared(record) => Some((*index, record.clone())),
                _ => None,
            })
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request(
                    "NotFound: durable Stream Session preparation was not found",
                )
            })?;
        // The owner decodes this input when it runs, so an input that does not decode is a read
        // error of the Prepared entry, not a refusal of this attempt.
        crate::grpc::resumed_input_schema(&prepared).map_err(|error| error.at(prepared_index))?;
        if prepared.attempt.attempt_id == attempt.attempt_id {
            return Err(WorkerExecutorError::invalid_request(
                "AttemptConflict: a Start attempt ID cannot be reused for resume or takeover",
            ));
        }

        let mut mappings = prepared.stream_mappings.clone();
        for (_, record) in &records {
            match record {
                StreamSessionRecord::Mapping(record) => {
                    if !mappings.contains(&record.mapping) {
                        mappings.push(record.mapping.clone());
                    }
                }
                StreamSessionRecord::RemoteResult(record) => {
                    for mapping in &record.stream_mappings {
                        if !mappings.contains(mapping) {
                            mappings.push(mapping.clone());
                        }
                    }
                }
                StreamSessionRecord::TopologyPrepared(record) => {
                    let binding = StreamBindingRecord::foreign(&record.mapping);
                    if !mappings.contains(&binding) {
                        mappings.push(binding);
                    }
                }
                StreamSessionRecord::TopologyActivated(record) => {
                    let binding = StreamBindingRecord::foreign(&record.mapping);
                    if !mappings.contains(&binding) {
                        mappings.push(binding);
                    }
                }
                StreamSessionRecord::ConsumerItemValue(record) if record.reobserves.is_none() => {
                    for mapping in &record.recursive_mappings {
                        if !mappings.contains(mapping) {
                            mappings.push(mapping.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        acceptance_mappings.into_iter().for_each(|mapping| {
            if !mappings.contains(&mapping) {
                mappings.push(mapping);
            }
        });

        let materialized_mappings = producer
            .materialize_bindings(&mappings)
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        let base_streams = StreamSession::open(
            producer.clone(),
            self.oplog.clone(),
            StreamRegistrationInvocation::Local(attempt.session_key.idempotency_key),
            mappings.iter().cloned(),
        )
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
        .with_rpc(self.rpc())
        .with_consumer_journal(self.durable_stream_consumer_journal())
        .with_auth_ctx(self.durable_stream_consumer_auth_ctx()?);
        let make_streams = |epoch, attempt_id| -> Result<StreamSession, WorkerExecutorError> {
            Ok(base_streams.clone().with_attachment(epoch, attempt_id))
        };

        for (_, record) in &records {
            if let StreamSessionRecord::ResumeAttempt(existing) = record
                && existing.attempt.attempt_id == attempt.attempt_id
            {
                if existing.attempt != attempt {
                    return Err(WorkerExecutorError::invalid_request(
                        "AttemptConflict: the resume attempt does not exactly match its persisted descriptor",
                    ));
                }
                let streams = make_streams(existing.accepted_epoch, attempt.attempt_id)?;
                drop(instance_guard);
                drop(session_guard);
                return Ok(DurableStreamingResumeAcceptance {
                    prepared,
                    prepared_index,
                    mappings: materialized_mappings,
                    streams,
                    epoch: existing.accepted_epoch,
                    replayed: true,
                });
            }
        }

        if attempt.expected_callee_fingerprint != self.get_initial_worker_metadata().fingerprint
            || attempt.expected_callee_fingerprint != prepared.attempt.expected_callee_fingerprint
            || attempt.attachment_id != prepared.attempt.attachment_id
        {
            return Err(WorkerExecutorError::invalid_request(
                "IncarnationMismatch: resume does not identify the persisted callee attachment",
            ));
        }
        if attempt.effective_identity != prepared.attempt.effective_identity {
            return Err(WorkerExecutorError::invalid_request(
                "Unauthorized: resume identity differs from the pinned caller and grant",
            ));
        }

        let crate::durable_host::durable_session::AuthoritativeAttachmentState {
            epoch: current_epoch,
            attempt_id: current_attempt_id,
            attached,
        } = make_streams(attempt.expected_epoch, attempt.attempt_id)?
            .authoritative_attachment_state()
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        if attempt.expected_epoch < current_epoch {
            return Err(WorkerExecutorError::invalid_request(format!(
                "StaleEpoch: current attachment epoch is {current_epoch}"
            )));
        }
        if attempt.expected_epoch > current_epoch {
            return Err(WorkerExecutorError::invalid_request(format!(
                "InvalidEpoch: current attachment epoch is {current_epoch}"
            )));
        }
        match (attempt.operation, attached) {
            (golem_common::model::durable_stream::StreamResumeOperation::Resume, false)
            | (golem_common::model::durable_stream::StreamResumeOperation::Takeover, true) => {}
            _ => {
                return Err(WorkerExecutorError::invalid_request(
                    "InvalidAttachmentState: resume requires Detached and takeover requires Attached",
                ));
            }
        }
        let current_streams = make_streams(current_epoch, current_attempt_id)?;
        current_streams
            .validate_resume_cursors(&attempt.cursors)
            .await
            .map_err(|error| {
                error.into_worker_executor_error(WorkerExecutorError::invalid_request)
            })?;

        let accepted_epoch = current_epoch.checked_add(1).ok_or_else(|| {
            WorkerExecutorError::invalid_request(
                "ResourceExhausted: durable attachment epoch cannot wrap",
            )
        })?;
        current_streams
            .commit_resume_attempt_locked(
                StreamSessionResumeAttemptRecord {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: attempt.session_key.idempotency_key,
                    attempt: attempt.clone(),
                    accepted_epoch,
                },
                session_guard,
                admission,
            )
            .await
            .map_err(|error| {
                error.into_worker_executor_error(WorkerExecutorError::invalid_request)
            })?;
        drop(instance_guard);

        let streams = make_streams(accepted_epoch, attempt.attempt_id)?;
        Ok(DurableStreamingResumeAcceptance {
            prepared,
            prepared_index,
            mappings: materialized_mappings,
            streams,
            epoch: accepted_epoch,
            replayed: false,
        })
    }
}

pub(in crate::worker) mod sessions;

/// A queued method that a resume attaches to, with the projection admission its session holds.
pub struct QueuedResume {
    pub attached: StreamSessionAttachedRecord,
    pub epoch: u64,
    pub streams: StreamSession,
    pub projection: Arc<SessionProjectionLease>,
}

#[cfg(test)]
mod tests {
    use super::retained_acceptance_matches;
    use golem_common::model::durable_stream::{
        AttachmentId, AttemptId, StreamSessionAcceptance, StreamSessionAttachedRecord,
        StreamSessionExpiryPolicy,
    };
    use golem_common::model::{InvocationId, OplogIndex};
    use test_r::test;

    /// After a failed committed read, a start that passes or a start that retires the worker
    /// ends the wake with the read error or the retirement. Any other start failure continues
    /// with both errors, and the read error stays the answer.
    #[test]
    fn a_wake_continues_only_after_a_start_that_fails_without_a_retirement() {
        use super::{FailedStreamRecoveryWake, StreamRecoveryWake};
        use golem_common::model::InterruptKind;
        use golem_service_base::error::worker_executor::WorkerExecutorError;
        use std::ops::ControlFlow;

        use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
        let unreadable = UnreadableOplog::new(
            &golem_common::model::AgentId::from_parts(7, 0x1628),
            OplogReadError::source_unavailable(
                OplogReadSource::Other("test"),
                "primary did not answer",
            ),
        );
        let read = WorkerExecutorError::from(unreadable.clone());
        let wake = || {
            StreamRecoveryWake::after_committed_read(unreadable.clone())
                .ok()
                .unwrap()
        };
        let lost = WorkerExecutorError::Interrupted {
            kind: InterruptKind::ShardLost,
        };
        let failed = WorkerExecutorError::unknown("the component did not load");

        assert!(matches!(wake().after_start(Ok(())), ControlFlow::Break(error) if error == read));
        assert!(
            matches!(wake().after_start(Err(lost.clone())), ControlFlow::Break(error) if error == lost)
        );
        assert!(matches!(
            wake().after_start(Err(failed.clone())),
            ControlFlow::Continue(FailedStreamRecoveryWake { read_error, start_error })
                if read_error == read && start_error == failed
        ));
    }

    fn execution_config(stdout: bool) -> Vec<u8> {
        golem_common::serialization::serialize(&(
            Vec::<u8>::new(),
            None::<Vec<(String, String)>>,
            stdout,
            false,
        ))
        .unwrap()
    }

    fn acceptance(route_scope: Option<&str>) -> StreamSessionAcceptance {
        StreamSessionAcceptance {
            public_session_id: "session".to_string(),
            route_scope: route_scope.map(str::to_string),
            expiry_policy: StreamSessionExpiryPolicy::Sliding { ttl_seconds: 60 },
            expiry_deadline_millis: Some(1_000),
            effective_identity: vec![1, 2],
            execution_config: execution_config(false),
            live_join_buffer_events: 16,
            transport_stream_ids: vec![1],
        }
    }

    fn retained(
        acceptance: StreamSessionAcceptance,
        attempt_id: AttemptId,
    ) -> StreamSessionAttachedRecord {
        StreamSessionAttachedRecord {
            format_version: 1,
            session_key: InvocationId(uuid::Uuid::from_u128(1)),
            attachment_id: AttachmentId(uuid::Uuid::from_u128(2)),
            attempt_id,
            epoch: 1,
            pending_invocation_oplog_index: OplogIndex::from_u64(3),
            acceptance,
        }
    }

    #[test]
    fn a_route_session_replay_with_a_fresh_attempt_deadline_and_caller_matches() {
        let retained = retained(
            acceptance(Some("route")),
            AttemptId(uuid::Uuid::from_u128(10)),
        );
        let requested = StreamSessionAcceptance {
            expiry_deadline_millis: Some(2_000),
            effective_identity: vec![1, 3],
            ..acceptance(Some("route"))
        };
        assert_eq!(
            retained_acceptance_matches(
                &retained,
                &requested,
                AttemptId(uuid::Uuid::from_u128(11))
            ),
            Ok(true)
        );
    }

    #[test]
    fn a_route_session_with_another_execution_configuration_does_not_match() {
        let retained = retained(
            acceptance(Some("route")),
            AttemptId(uuid::Uuid::from_u128(10)),
        );
        for requested in [
            StreamSessionAcceptance {
                execution_config: execution_config(true),
                ..acceptance(Some("route"))
            },
            StreamSessionAcceptance {
                expiry_policy: StreamSessionExpiryPolicy::Sliding { ttl_seconds: 61 },
                ..acceptance(Some("route"))
            },
            StreamSessionAcceptance {
                live_join_buffer_events: 17,
                ..acceptance(Some("route"))
            },
        ] {
            assert_eq!(
                retained_acceptance_matches(
                    &retained,
                    &requested,
                    AttemptId(uuid::Uuid::from_u128(10))
                ),
                Ok(false),
                "{requested:?}"
            );
        }
    }

    #[test]
    fn a_session_without_a_route_must_repeat_the_attempt_the_deadline_and_the_caller() {
        let attempt = AttemptId(uuid::Uuid::from_u128(10));
        let retained = retained(acceptance(None), attempt);
        assert_eq!(
            retained_acceptance_matches(&retained, &acceptance(None), attempt),
            Ok(true)
        );
        assert_eq!(
            retained_acceptance_matches(
                &retained,
                &StreamSessionAcceptance {
                    effective_identity: vec![1, 3],
                    ..acceptance(None)
                },
                attempt
            ),
            Ok(false)
        );
        assert_eq!(
            retained_acceptance_matches(
                &retained,
                &acceptance(None),
                AttemptId(uuid::Uuid::from_u128(11))
            ),
            Ok(false)
        );
        assert_eq!(
            retained_acceptance_matches(
                &retained,
                &StreamSessionAcceptance {
                    expiry_deadline_millis: Some(2_000),
                    ..acceptance(None)
                },
                attempt
            ),
            Ok(false)
        );
    }

    #[test]
    fn an_unreadable_retained_configuration_is_a_read_error_only_when_it_decides_the_match() {
        let attempt = AttemptId(uuid::Uuid::from_u128(10));
        [None, Some("route")].into_iter().for_each(|route| {
            let retained = retained(
                StreamSessionAcceptance {
                    execution_config: vec![99],
                    ..acceptance(route)
                },
                attempt,
            );
            assert!(
                retained_acceptance_matches(&retained, &acceptance(route), attempt).is_err(),
                "{route:?}"
            );
            assert_eq!(
                retained_acceptance_matches(
                    &retained,
                    &StreamSessionAcceptance {
                        live_join_buffer_events: 17,
                        ..acceptance(route)
                    },
                    attempt
                ),
                Ok(false),
                "{route:?}"
            );
        });
        let retained = retained(
            StreamSessionAcceptance {
                execution_config: vec![99],
                ..acceptance(None)
            },
            attempt,
        );
        assert_eq!(
            retained_acceptance_matches(
                &retained,
                &acceptance(None),
                AttemptId(uuid::Uuid::from_u128(11))
            ),
            Ok(false)
        );
    }

    /// Only a read of the history that failed for a time wakes the committed invocation. A read
    /// that failed for good fails the agent and is returned as it is.
    #[test]
    fn only_a_temporary_read_failure_wakes_a_committed_invocation() {
        use super::StreamRecoveryWake;
        use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
        use golem_common::model::AgentId;
        use golem_service_base::error::worker_executor::WorkerExecutorError;

        let agent_id = AgentId::from_parts(7, 0x1628);
        let unavailable = UnreadableOplog::new(
            &agent_id,
            OplogReadError::source_unavailable(
                OplogReadSource::Other("test"),
                "primary did not answer",
            ),
        );
        assert!(StreamRecoveryWake::after_committed_read(unavailable).is_ok());
        let failed = UnreadableOplog::new(
            &agent_id,
            OplogReadError::corruption(OplogReadSource::Other("test"), "oplog entry 9 is corrupt"),
        );
        assert_eq!(
            StreamRecoveryWake::after_committed_read(failed.clone()).err(),
            Some(WorkerExecutorError::from(failed))
        );
    }
}
