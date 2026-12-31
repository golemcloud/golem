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

use super::{
    Arc, HasAll, HashMap, InvocationAccepted, InvocationRequest, InvocationResponse,
    InvocationSessionResult, InvocationSessionState, InvocationStart, PersistedInvocationTarget,
    ResponseLease, ResumeAttach, ResumeIdentity, SessionError, SessionStreamRole, UsesAllDeps,
    WorkerCtx, WorkerExecutorError, WorkerExecutorImpl, build_resume_attempt,
    durable_stream_mapping_to_proto, end_unless_current_attachment, ends_only_the_attachment,
    invocation_response, is_attachment_termination, persisted_result_and_finished,
    resume_preparation_failure, resume_rejection, resumed_input_schema, route_durable_request,
    send_attachment_revocation, send_protocol_failure, send_resumed_finished,
    until_response_closed, with_input_server_terminals,
};

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static>
    WorkerExecutorImpl<Ctx, Svcs>
{
    pub(super) async fn run_resumed_agent_session(
        &self,
        resume: ResumeAttach,
        mut inbound: tonic::Streaming<InvocationRequest>,
        outward: super::InvocationSessionSender,
        mut protocol_state: InvocationSessionState,
        response_lease: ResponseLease,
        scope: &crate::worker::tasks::TaskScope,
    ) {
        let rejection_identity = (resume.idempotency_key, resume.agent_id);
        let mut was_queued = false;
        let mut attachment_ended = false;
        let mut queued_resume_failed = false;
        let mut captured_method_input = None;
        let mut _queued_connection = None;
        let result = async {
            Self::validate_auth_ctx(&resume.auth_ctx)?;
            let attempt = build_resume_attempt(
                &resume,
                self.services
                    .config()
                    .limits
                    .live_stream_event_broadcast_capacity
                    .get(),
            )?;
            let lookup = InvocationStart {
                target: resume.agent_id.map(|agent_id| {
                    golem_api_grpc::proto::golem::worker::AgentTarget {
                        target: Some(
                            golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                                agent_id,
                            ),
                        ),
                    }
                }),
                idempotency_key: resume.idempotency_key.map(|key| {
                    golem_common::model::IdempotencyKey::from_uuid(uuid::Uuid::from(key)).into()
                }),
                auth_ctx: resume.auth_ctx.clone(),
                caller: resume.caller.clone(),
                environment_id: resume.environment_id,
                mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32,
                ..Default::default()
            };
            let resolved = self.resolve_request_target(&lookup).await?;
            let (worker, _response_lease) = self
                .get_or_create_pending_for_lookup(
                    &lookup,
                    &resolved,
                    Some(attempt.session_key.callee_fingerprint),
                )
                .await?
                .ok_or_else(|| {
                    WorkerExecutorError::invalid_request(
                        "NotFound: durable Stream Session worker was not found",
                    )
                })?;
            scope
                .bind(&worker.tasks)
                .map_err(WorkerExecutorError::runtime)?;
            let method = match worker.accepted_invocation_payload(&attempt.session_key.idempotency_key).await? {
                Some(golem_common::model::agent::AgentInvocationPayload::AgentMethod { method_name, input, .. }) => {
                    captured_method_input = Some(golem_common::serialization::serialize(&input).map_err(WorkerExecutorError::runtime)?);
                    Some(method_name)
                }
                _ => None,
            };
            let mut queued_attachment = None;
            if let Some(crate::worker::QueuedResume { attached, epoch, streams, projection }) = worker.resume_queued_method(&attempt).await? {
                let pending = InvocationResponse { response: Some(invocation_response::Response::Accepted(InvocationAccepted {
                    agent_id: resume.agent_id,
                    idempotency_key: resume.idempotency_key,
                    environment_id: resume.environment_id,
                    callee_fingerprint: resume.expected_callee_fingerprint,
                    attachment_id: Some(attached.attachment_id.0.into()),
                    attempt_id: resume.attempt_id,
                    epoch,
                    method_name: method,
                    ..Default::default()
                })) };
                protocol_state.validate_response(&pending).map_err(WorkerExecutorError::runtime)?;
                was_queued = true;
                _queued_connection = Some(streams.hold_connection());
                *response_lease.lock().unwrap() = streams.response_lease();
                let wait = async {
                    outward.send(pending).await.map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                    tokio::select! {
                        ready = worker.clone().wait_method_session_ready(attempt.session_key.idempotency_key) => ready.map(|_| ()),
                        _ = outward.closed() => Err(WorkerExecutorError::runtime("queued resume transport closed")),
                        _ = inbound.message() => Err(WorkerExecutorError::invalid_request("stream controls require execution readiness")),
                    }
                }.await;
                if let Err(error) = wait {
                    self.detach_durable_attachment(Some(streams)).await;
                    return Err(error);
                }
                if end_unless_current_attachment(
                    &outward,
                    &streams,
                    "the durable attachment was fenced by a later epoch",
                )
                .await
                {
                    attachment_ended = true;
                    return Err(WorkerExecutorError::runtime("queued resume attachment was fenced"));
                }
                queued_attachment = Some((streams, projection));
            }
            if let Some((streams, projection)) = queued_attachment {
                let result = worker.resume_durable_streaming_invocation_with_projection(attempt, projection).await;
                if result.is_err() {
                    queued_resume_failed = true;
                    self.detach_durable_attachment(Some(streams)).await;
                }
                result
            } else {
                worker.resume_durable_streaming_invocation(attempt).await
            }
        }
        .await;
        let mut acceptance = match result {
            Ok(acceptance) => acceptance,
            Err(error) => {
                if attachment_ended {
                    return;
                }
                if queued_resume_failed {
                    super::abort_worker_failure(&outward, error).await;
                    return;
                }
                if was_queued {
                    super::send_worker_failure(&outward, error).await;
                    return;
                }
                tracing::warn!(
                    agent_id = ?resume.agent_id,
                    attempt_id = ?resume.attempt_id,
                    error = %error,
                    "Durable invocation session resume was rejected"
                );
                let rejection = InvocationResponse {
                    response: Some(invocation_response::Response::Rejected(resume_rejection(
                        error,
                        rejection_identity,
                    ))),
                };
                if protocol_state.validate_response(&rejection).is_ok() {
                    let _ = outward.send(rejection).await;
                }
                return;
            }
        };
        let durable_attachment = acceptance.streams.clone();
        let _connection = durable_attachment.hold_connection();
        *response_lease.lock().unwrap() = durable_attachment.response_lease();
        let forwarder_stopped = tokio_util::sync::CancellationToken::new();
        until_response_closed(&outward, &forwarder_stopped, async {
            let result = async {
                let component_revision = acceptance
                    .prepared
                    .attempt
                    .invocation
                    .target_component_revision;
                let (input_schema, input_element_types) =
                    resumed_input_schema(&acceptance.prepared)
                        .map_err(|error| error.at(acceptance.prepared_index))?;
                acceptance.streams = acceptance.streams.clone().with_input_schema(
                    Arc::new(input_schema),
                    component_revision,
                    input_element_types,
                );
                let cursor_map = resume
                    .cursors
                    .iter()
                    .filter_map(|cursor| {
                        let stream_id = cursor.stream_id.map(|stream_id| {
                            golem_common::model::durable_stream::StreamId(stream_id.into())
                        })?;
                        let offset = cursor
                            .last_observed_offset
                            .as_ref()
                            .and_then(|offset| offset.as_slice().try_into().ok())
                            .and_then(|offset| {
                                golem_common::model::durable_stream::StreamOffset::from_bytes(
                                    offset,
                                )
                                .ok()
                            });
                        Some((stream_id, offset))
                    })
                    .collect::<HashMap<_, _>>();
                let terminal_cursor_stream_ids = acceptance
                    .streams
                    .terminal_output_cursor_stream_ids(&cursor_map)
                    .await
                    .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::invalid_request))?;
                let mut terminal_cursor_stream_ids = terminal_cursor_stream_ids.into_iter().collect::<Vec<_>>();
                terminal_cursor_stream_ids.sort();
                Ok::<_, WorkerExecutorError>((acceptance, cursor_map, terminal_cursor_stream_ids))
            }
            .await;
        let (acceptance, cursor_map, terminal_cursor_stream_ids) = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    agent_id = ?resume.agent_id,
                    attempt_id = ?resume.attempt_id,
                    error = %error,
                    "Durable invocation session resume preparation failed"
                );
                answer_preparation_failure(
                    &outward,
                    &mut protocol_state,
                    was_queued,
                    error,
                    rejection_identity,
                )
                .await;
                return;
            }
        };
        let input_streams = async {
            let high_waters = acceptance.streams.input_high_waters().await?;
            let terminals = acceptance.streams.input_server_terminals().await?;
            let stream_mappings = with_input_server_terminals(
                acceptance
                    .mappings
                    .iter()
                    .map(|mapping| {
                        durable_stream_mapping_to_proto(
                            mapping,
                            high_waters.get(&mapping.transport_stream_id),
                        )
                    })
                    .collect(),
                &terminals,
            )
            .map_err(SessionError::from)?;
            Ok::<_, SessionError>((high_waters, stream_mappings))
        }
        .await;
        let (high_waters, stream_mappings) = match input_streams {
            Ok(input_streams) => input_streams,
            Err(error) => {
                let error = error.into_worker_executor_error(WorkerExecutorError::runtime);
                tracing::warn!(
                    agent_id = ?resume.agent_id,
                    attempt_id = ?resume.attempt_id,
                    error = %error,
                    "Durable invocation session resume could not read its input streams"
                );
                answer_preparation_failure(
                    &outward,
                    &mut protocol_state,
                    was_queued,
                    error,
                    rejection_identity,
                )
                .await;
                return;
            }
        };

        let state = Arc::new(tokio::sync::Mutex::new(protocol_state));
        let (responses, mut response_rx) = super::InvocationSessionSender::channel(32);
        let response_state = state.clone();
        let outward_forwarder = outward.clone();
        let forwarder_guard = forwarder_stopped.clone().drop_guard();
        let forwarder = tokio::spawn(async move {
            let _guard = forwarder_guard;
            while let Some(response) = response_rx.recv().await {
                let response = match response {
                    Ok(response) => response,
                    Err(error) => {
                        outward_forwarder.abort(error).await;
                        return;
                    }
                };
                if let Err(error) = response_state.lock().await.validate_response(&response) {
                    tracing::error!(
                        error,
                        ?response,
                        "Invalid resumed invocation session response"
                    );
                    outward_forwarder.abort(tonic::Status::internal(error)).await;
                    return;
                }
                if outward_forwarder.send(response).await.is_err() {
                    return;
                }
            }
        });
        let streams = acceptance.streams;
        let known_output_mapping_ids = acceptance
            .mappings
            .iter()
            .filter(|mapping| mapping.role.direction() == SessionStreamRole::Output)
            .map(|mapping| mapping.transport_stream_id)
            .collect::<Vec<_>>();
        if responses
            .send(InvocationResponse {
                response: Some((if was_queued { invocation_response::Response::Ready } else { invocation_response::Response::Accepted })(
                    InvocationAccepted {
                        agent_id: resume.agent_id,
                        idempotency_key: resume.idempotency_key,
                        component_revision: Some(
                            acceptance
                                .prepared
                                .attempt
                                .invocation
                                .target_component_revision
                                .get(),
                        ),
                        attachment_id: Some(acceptance.prepared.attempt.attachment_id.0.into()),
                        attempt_id: resume.attempt_id,
                        epoch: acceptance.epoch,
                        stream_mappings,
                        environment_id: Some(
                            acceptance
                                .prepared
                                .attempt
                                .session_key
                                .callee_environment_id
                                .into(),
                        ),
                        callee_fingerprint: Some(
                            acceptance
                                .prepared
                                .attempt
                                .expected_callee_fingerprint
                                .0
                                .into(),
                        ),
                        joined_origin_observer: false,
                        method_name: match &acceptance.prepared.attempt.invocation.target {
                            PersistedInvocationTarget::AgentMethod { method_name } => Some(method_name.clone()),
                            PersistedInvocationTarget::ExternalTool { .. } => None,
                        },
                        tool_name: match &acceptance.prepared.attempt.invocation.target {
                            PersistedInvocationTarget::ExternalTool { tool_name, .. } => Some(tool_name.clone()),
                            PersistedInvocationTarget::AgentMethod { .. } => None,
                        },
                        command_path: match &acceptance.prepared.attempt.invocation.target {
                            PersistedInvocationTarget::ExternalTool { command_path, .. } => command_path.clone(),
                            PersistedInvocationTarget::AgentMethod { .. } => Vec::new(),
                        },
                        terminal_cursor_stream_ids: terminal_cursor_stream_ids.into_iter().map(|id| id.0.into()).collect(),
                        captured_method_input,
                    },
                )),
            })
            .await
            .is_err()
        {
            return;
        }
        if acceptance.replayed
            && end_unless_current_attachment(
                &responses,
                &streams,
                "the replayed attachment attempt has been fenced by a later epoch",
            )
            .await
        {
            drop(responses);
            let _ = forwarder.await;
            return;
        }
        let attachment_revoked = streams.wait_for_attachment_revocation();
        tokio::pin!(attachment_revoked);
        let native_tool = matches!(
            acceptance.prepared.attempt.invocation.target,
            PersistedInvocationTarget::ExternalTool { .. }
        );
        let early_output_ids = acceptance.prepared.stream_mappings.iter()
            .filter(|mapping| mapping.role.direction() == SessionStreamRole::Output)
            .map(|mapping| mapping.transport_stream_id).collect::<Vec<_>>();
        let mut output_pump = streams.producer.tasks().children();
        let pumped_outputs = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        if !early_output_ids.is_empty() {
            let output_streams = streams.clone();
            let output_responses = responses.clone();
            let output_cursors = cursor_map.clone();
            let ids = early_output_ids.clone();
            let pumped_outputs = pumped_outputs.clone();
            output_pump.spawn(async move {
                output_streams.pump_output_streams_once(&output_cursors, &ids, &ids, &pumped_outputs, &output_responses).await
            });
        }

        let (persisted_result, already_finished) = loop {
            let changed = streams.producer.session_records_changed().notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (persisted_result, already_finished) =
                match persisted_result_and_finished(&streams, native_tool).await {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        send_protocol_failure(&responses, error).await;
                        return;
                    }
                };
            if persisted_result.is_some() || already_finished.is_some() {
                break (persisted_result, already_finished);
            }
            tokio::select! {
                () = &mut changed => {}
                pumped = output_pump.join_next(), if !output_pump.is_empty() => {
                    let result = pumped.expect("output pump is not empty")
                        .map_err(|error| SessionError::from(format!("durable output pump task failed: {error}")))
                        .and_then(|result| result);
                    if let Err(error) = result {
                        if !ends_only_the_attachment(&error) {
                            send_protocol_failure(&responses, error).await;
                        }
                        return;
                    }
                },
                request = inbound.message() => match request {
                    Ok(Some(request)) => {
                        if let Err(error) = route_durable_request(&streams, &responses, &state, request).await {
                            if !ends_only_the_attachment(&error) {
                                send_protocol_failure(&responses, error).await;
                            }
                            return;
                        }
                    }
                    Ok(None) | Err(_) => return,
                },
                revocation = &mut attachment_revoked => {
                    send_attachment_revocation(&responses, revocation).await;
                    return;
                },
            }
        };
        if let Some(result) = persisted_result
            && responses
                .send(InvocationResponse {
                    response: Some(invocation_response::Response::Result(
                        InvocationSessionResult {
                            new_stream_mappings: result.1.clone(),
                            result: Some(result.0),
                            component_revision: Some(
                                acceptance
                                    .prepared
                                    .attempt
                                    .invocation
                                    .target_component_revision
                                    .get(),
                            ),
                            agent_id: resume.agent_id,
                            idempotency_key: resume.idempotency_key,
                            fuel_consumed: None,
                            status: None,
                            oplog_index: None,
                            agent_fingerprint: resume.expected_callee_fingerprint,
                            background_failure: None,
                        },
                    )),
                })
                .await
                .is_err()
            {
                return;
            }

        let root_output_mapping_ids = match streams.session_root_output_mapping_ids().await {
            Ok(root_output_mapping_ids) => root_output_mapping_ids,
            Err(error) => {
                send_protocol_failure(&responses, error).await;
                return;
            }
        };
        {
            let output_streams = streams.clone();
            let output_responses = responses.clone();
            output_pump.spawn(async move {
                output_streams
                    .pump_output_streams_once(
                        &cursor_map,
                        &root_output_mapping_ids,
                        &known_output_mapping_ids,
                        &pumped_outputs,
                        &output_responses,
                    )
                    .await
            });
            loop {
                tokio::select! {
                    result = output_pump.join_next() => {
                        let result = match result {
                            Some(Ok(result)) => result,
                            Some(Err(error)) => Err(format!(
                                "durable output pump task failed: {error}"
                            ).into()),
                            None => Err("durable output pump task stopped unexpectedly".to_string().into()),
                        };
                        match result {
                            Err(error) if is_attachment_termination(&error) => {}
                            Err(error) => {
                                if !ends_only_the_attachment(&error) {
                                    send_protocol_failure(&responses, error).await;
                                }
                                return;
                            }
                            Ok(()) => {}
                        }
                        if output_pump.is_empty() { break; }
                    }
                    request = inbound.message() => match request {
                        Ok(Some(request)) => {
                            if let Err(error) = route_durable_request(&streams, &responses, &state, request).await {
                                if !ends_only_the_attachment(&error) {
                                    send_protocol_failure(&responses, error).await;
                                }
                                return;
                            }
                        }
                        Ok(None) | Err(_) => {
                            output_pump.shutdown().await;
                            return;
                        },
                    },
                    revocation = &mut attachment_revoked => {
                        output_pump.shutdown().await;
                        send_attachment_revocation(&responses, revocation).await;
                        return;
                    }
                }
            }
        }
        if let Some(result) = already_finished {
            send_resumed_finished::<Ctx, _>(self, &responses, &streams, result).await;
            drop(responses);
            let _ = forwarder.await;
            return;
        }
        if native_tool && let Err(error) = streams.complete().await {
            send_protocol_failure(&responses, error).await;
            drop(responses);
            let _ = forwarder.await;
            return;
        }
        let finished = streams.wait_persisted_finished();
        tokio::pin!(finished);
        let result = loop {
            tokio::select! {
                result = &mut finished => break result,
                request = inbound.message() => match request {
                    Ok(Some(request)) => {
                        if let Err(error) = route_durable_request(&streams, &responses, &state, request).await {
                            if !ends_only_the_attachment(&error) {
                                send_protocol_failure(&responses, error).await;
                            }
                            return;
                        }
                    }
                    Ok(None) | Err(_) => return,
                },
                revocation = &mut attachment_revoked => {
                    send_attachment_revocation(&responses, revocation).await;
                    return;
                },
            }
        };
        if let Err(error) = streams.pump_input_cancellations(&responses, &high_waters).await {
            send_protocol_failure(&responses, error).await;
            drop(responses);
            let _ = forwarder.await;
            return;
        }
        match result {
            Ok(result) => send_resumed_finished::<Ctx, _>(self, &responses, &streams, result).await,
            Err(error) => send_protocol_failure(&responses, error).await,
        }
        drop(responses);
        let _ = forwarder.await;
        })
        .await;
        self.detach_durable_attachment(Some(durable_attachment))
            .await;
    }
}

/// Sends the answer to a failure while preparing the resumed attachment.
async fn answer_preparation_failure(
    outward: &super::InvocationSessionSender,
    protocol_state: &mut InvocationSessionState,
    queued_accepted: bool,
    error: WorkerExecutorError,
    identity: ResumeIdentity,
) {
    match resume_preparation_failure(queued_accepted, error, identity) {
        Ok(rejection) => {
            if protocol_state.validate_response(&rejection).is_ok() {
                let _ = outward.send(rejection).await;
            }
        }
        Err(status) => outward.abort(status).await,
    }
}
