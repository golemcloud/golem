// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

//! Session protocol driver and cancellation drain.
//!
//! A transport loss after a resume request is ambiguous: `RecoveryProgress::pending` retains the
//! exact attempt ID and operation until acceptance or an authoritative attachment-state rejection.
//! Retained input credits are released only after an ACK or accepted high-water mark proves that
//! the executor persisted the corresponding frame.

use futures::StreamExt;
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::{
    AgentId as ProtoAgentId, InvocationAccepted, InvocationRejectionReason, InvocationRequest,
    InvocationSessionCompletion, InvocationStart, ResumeAttach, ResumeOperation, StreamCursor,
    StreamDirection, StreamEnd, StreamTerminalAuthor, input_stream_item, invocation_request,
    invocation_response, invocation_session_completion, stream_error, stream_terminal,
};
use golem_common::model::durable_stream::{StreamError, StreamTerminal};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentId, InvocationId, InvocationRequestKey, OwnedAgentId};
use prost::Message;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::progress::{Command, InputProgress, InputStreams, OutputProgress, RecoveryProgress};
use super::transport::SessionTransport;
use super::{HttpSessionError, HttpSessionEvent, HttpSessionLimits, SessionOutput, SessionOwner};
use crate::service::worker::{
    CallWorkerExecutorError, InvocationRequestStream, InvocationResponseStream, WorkerServiceError,
};

pub(super) async fn run_session(
    owner: SessionOwner,
    agent: ProtoAgentId,
    start: InvocationStart,
    transport: Arc<dyn SessionTransport>,
    limits: HttpSessionLimits,
    mut commands: mpsc::Receiver<Command>,
    mut controls: mpsc::Receiver<Command>,
    events: SessionOutput,
    completed: Arc<AtomicBool>,
    cleanup_identity: Arc<OnceLock<(OwnedAgentId, InvocationId)>>,
    cancelled: CancellationToken,
) {
    let mut inputs = InputStreams::default();
    let mut accepted: Option<InvocationAccepted> = None;
    let mut output = OutputProgress::default();
    let mut recovery = RecoveryProgress::default();
    let mut first = true;
    let mut commands_open = true;
    let mut controls_open = true;

    'attempts: loop {
        if cancelled.is_cancelled() {
            return;
        }
        let (request_tx, request_rx) =
            mpsc::channel::<InvocationRequest>(limits.retained_input_frames + 2);
        let tail: InvocationRequestStream =
            Box::pin(tokio_stream::wrappers::ReceiverStream::new(request_rx));
        let first_request;
        // Each resume that the executor accepts raises the attachment epoch by one.
        let mut epoch_step = u64::from(!first);
        let call = if first {
            first = false;
            first_request = InvocationRequest {
                request: Some(invocation_request::Request::Start(start.clone())),
            };
            transport.start(start.clone(), tail).await
        } else {
            let Some(identity) = accepted.as_ref() else {
                send_error(&events, HttpSessionError::TransportUnavailable).await;
                return;
            };
            let deadline = recovery.deadline_after_loss(limits.retry_deadline);
            let started = *recovery.started.get_or_insert_with(Instant::now);
            // A connection can outlive many executors, so only the deadline bounds its recovery.
            let attempts_exhausted =
                owner == SessionOwner::Exchange && recovery.attempts >= limits.max_resume_attempts;
            if attempts_exhausted || Instant::now() >= deadline {
                crate::metrics::record_http_session_reattach_outcome(
                    "exhausted",
                    started.elapsed(),
                );
                send_error(&events, HttpSessionError::ResumeExhausted).await;
                return;
            }
            recovery.attempts += 1;
            crate::metrics::record_http_session_reattach_attempt();
            debug!(attempt = recovery.attempts, "HTTP session reattach attempt");
            let resume = recovery
                .pending
                .get_or_insert_with(|| make_resume(identity, &output.cursors, start.caller.clone()))
                .clone();
            first_request = InvocationRequest {
                request: Some(invocation_request::Request::ResumeAttach(resume.clone())),
            };
            match tokio::time::timeout_at(deadline, async {
                sleep(limits.retry_delay).await;
                transport.resume(resume, tail).await
            })
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    crate::metrics::record_http_session_reattach_outcome(
                        "expired",
                        started.elapsed(),
                    );
                    send_error(&events, HttpSessionError::ResumeExhausted).await;
                    return;
                }
            }
        };
        let mut responses = match call {
            Ok(responses) => responses,
            Err(WorkerServiceError::InternalCallError(
                CallWorkerExecutorError::MessageTooLarge(status),
            )) => {
                send_error(
                    &events,
                    HttpSessionError::MessageTooLarge(status.to_string()),
                )
                .await;
                return;
            }
            Err(_) if accepted.is_some() => continue,
            Err(_) => {
                send_error(&events, HttpSessionError::TransportUnavailable).await;
                return;
            }
        };
        let mut protocol = InvocationSessionState::default();
        if let Err(error) = protocol.validate_trusted_request(&first_request) {
            send_error(&events, HttpSessionError::Protocol(error)).await;
            return;
        }
        let decision = if let Some(deadline) = recovery.deadline {
            match tokio::time::timeout_at(deadline, responses.next()).await {
                Ok(decision) => decision,
                Err(_) => {
                    if let Some(started) = recovery.started {
                        crate::metrics::record_http_session_reattach_outcome(
                            "expired",
                            started.elapsed(),
                        );
                    }
                    send_error(&events, HttpSessionError::ResumeExhausted).await;
                    return;
                }
            }
        } else {
            responses.next().await
        };
        let Some(decision) = decision else {
            if accepted.is_some() {
                continue;
            } else {
                send_error(&events, HttpSessionError::TransportUnavailable).await;
                return;
            }
        };
        let decision = match decision {
            Ok(response) => response,
            Err(status)
                if golem_service_support::retriable_error::is_grpc_message_size_limit(&status) =>
            {
                send_error(
                    &events,
                    HttpSessionError::MessageTooLarge(status.to_string()),
                )
                .await;
                return;
            }
            Err(_) if accepted.is_some() => continue,
            Err(_) => {
                send_error(&events, HttpSessionError::TransportUnavailable).await;
                return;
            }
        };
        if let Err(error) = protocol.validate_response(&decision) {
            if accepted.is_some()
                && matches!(
                    decision.response,
                    Some(invocation_response::Response::Accepted(_))
                )
            {
                crate::metrics::record_http_session_stale_fencing();
            }
            send_error(&events, HttpSessionError::Protocol(error)).await;
            return;
        }
        let mut current = match decision.response.unwrap() {
            invocation_response::Response::Accepted(current) => current,
            invocation_response::Response::Rejected(rejected)
                if accepted.is_some()
                    && rejected.reason() == InvocationRejectionReason::InvalidAttachmentState =>
            {
                let Some(previous) = recovery.pending.take() else {
                    send_error(&events, HttpSessionError::Rejected(None)).await;
                    return;
                };
                let operation = if previous.operation() == ResumeOperation::Resume {
                    ResumeOperation::Takeover
                } else {
                    ResumeOperation::Resume
                };
                recovery.pending = Some(make_resume(
                    accepted.as_ref().unwrap(),
                    &output.cursors,
                    start.caller.clone(),
                ));
                recovery.pending.as_mut().unwrap().operation = operation as i32;
                continue;
            }
            invocation_response::Response::Rejected(rejected) => {
                tracing::warn!(
                    reason = rejected.reason,
                    error = %rejected.error,
                    worker_error = ?rejected.worker_error,
                    "HTTP invocation session was rejected"
                );
                let error = if rejected.reason() == InvocationRejectionReason::IdempotencyConflict {
                    HttpSessionError::InvocationIdentityConflict(rejected.error)
                } else {
                    HttpSessionError::Rejected(
                        rejected
                            .worker_error
                            .and_then(|error| error.try_into().ok())
                            .map(Box::new),
                    )
                };
                send_error(&events, error).await;
                return;
            }
            _ => unreachable!(),
        };
        if accepted.is_none() && current.component_revision.is_none() {
            if current.agent_id != Some(agent) || current.method_name != start.method_name {
                send_error(
                    &events,
                    HttpSessionError::Protocol("acceptance changed target".into()),
                )
                .await;
                return;
            }
            if !send_event(
                &events,
                &cancelled,
                HttpSessionEvent::QueuedAccepted(current.clone()),
            )
            .await
                && owner == SessionOwner::Exchange
            {
                cancelled.cancel();
                return;
            }
        }
        if owner == SessionOwner::Connection && current.component_revision.is_none() {
            // The executor keeps a queued session, so the connection can resume it.
            if accepted
                .as_ref()
                .is_some_and(|expected| !continues(expected, &current, epoch_step))
            {
                crate::metrics::record_http_session_stale_fencing();
                send_error(
                    &events,
                    HttpSessionError::Protocol("resume acceptance identity changed".into()),
                )
                .await;
                return;
            }
            recovery.attached();
            accepted = Some(current.clone());
            epoch_step = 0;
        }
        while current.component_revision.is_none() {
            let response = tokio::select! {
                _ = cancelled.cancelled() => return,
                response = responses.next() => response,
            };
            let Some(Ok(response)) = response else {
                if owner == SessionOwner::Connection {
                    continue 'attempts;
                }
                send_error(&events, HttpSessionError::TransportUnavailable).await;
                return;
            };
            if let Err(error) = protocol.validate_response(&response) {
                send_error(&events, HttpSessionError::Protocol(error)).await;
                return;
            }
            match response.response {
                Some(invocation_response::Response::Ready(ready)) => current = ready,
                Some(invocation_response::Response::AttachmentRevoked(_))
                    if owner == SessionOwner::Connection =>
                {
                    continue 'attempts;
                }
                // The failure does not prove that the queued invocation ended, so an exchange
                // still has to withdraw it. A connection never does.
                Some(invocation_response::Response::Finished(finished))
                    if owner == SessionOwner::Connection =>
                {
                    record_completion(&finished, &completed);
                    send_event(&events, &cancelled, HttpSessionEvent::Finished(finished)).await;
                    return;
                }
                _ => {
                    send_error(&events, HttpSessionError::Rejected(None)).await;
                    return;
                }
            }
        }
        let was_ready = accepted
            .as_ref()
            .is_some_and(|accepted| accepted.component_revision.is_some());
        if let Some(expected) = accepted.as_ref() {
            if !continues(expected, &current, epoch_step) {
                crate::metrics::record_http_session_stale_fencing();
                send_error(
                    &events,
                    HttpSessionError::Protocol("resume acceptance identity changed".into()),
                )
                .await;
                return;
            }
        } else if current.agent_id != Some(agent) || current.method_name != start.method_name {
            send_error(
                &events,
                HttpSessionError::Protocol("acceptance changed target".into()),
            )
            .await;
            return;
        }
        if !was_ready {
            match accepted_identity(&current) {
                Ok(identity) => {
                    let _ = cleanup_identity.set(identity);
                }
                Err(error) => {
                    send_error(&events, error).await;
                    return;
                }
            }
            if !send_event(
                &events,
                &cancelled,
                HttpSessionEvent::Accepted(current.clone()),
            )
            .await
                && owner == SessionOwner::Exchange
            {
                cancelled.cancel();
            }
        }
        recovery.attached();
        // The attempt cap already bounds an exchange, and the first readiness is progress.
        if owner == SessionOwner::Exchange || !was_ready {
            recovery.progressed();
        }
        // A resumed attachment may have persisted frames whose acknowledgements were lost.
        match inputs.attach(&current) {
            Ok(true) => recovery.progressed(),
            Ok(false) => {}
            Err(error) => {
                send_error(&events, error).await;
                return;
            }
        }
        let epoch = current.epoch;
        accepted = Some(current);

        'replay: for input in inputs.values() {
            for retained_frame in &input.retained {
                let request = input.with_attachment(retained_frame.request.clone(), epoch);
                if let Err(error) = protocol.validate_trusted_request(&request) {
                    send_error(&events, HttpSessionError::Protocol(error)).await;
                    return;
                }
                if request_tx.send(request).await.is_err() {
                    break 'replay;
                }
            }
        }
        // Output disposal is durable only once its terminal response is observed. Reissue any
        // still-pending controls after every accepted attachment.
        for stream_id in output.pending_disposals.iter().copied().collect::<Vec<_>>() {
            if request_tx.is_closed() {
                break;
            }
            let Some(&durable_id) = output.controls.get(&stream_id) else {
                continue;
            };
            if output.terminals.contains(&durable_id) {
                continue;
            }
            let request = output_cancel_request(stream_id, durable_id, epoch);
            if let Err(error) = protocol.validate_trusted_request(&request) {
                send_error(&events, HttpSessionError::Protocol(error)).await;
                return;
            }
            if request_tx.send(request).await.is_err() {
                break;
            }
        }

        loop {
            // A connection that is gone has no more items once its queued commands are sent. Its
            // open streams then end, and the session detaches when the executor has it all. The
            // executor ends the outputs that the invocation returns after that.
            let disconnected =
                owner == SessionOwner::Connection && events.sender.is_closed() && !commands_open;
            if disconnected {
                for (_, input) in inputs.iter_mut() {
                    input.disposal_pending = !input.terminal;
                }
                if inputs.all_settled() && output.all_ended() {
                    return;
                }
            }
            // The executor may close its request side before delivering its final responses.
            // Keep draining them; only response loss requires another attachment.
            let mut disposals = inputs
                .iter_mut()
                .filter(|(_, input)| {
                    input.disposal_pending && !input.terminal && input.retained.is_empty()
                })
                .map(|(stream_id, input)| disposal_request(stream_id, input, epoch))
                .collect::<Vec<_>>();
            if disconnected {
                disposals.extend(output.dispose_open(epoch));
            }
            for request in disposals {
                if request_tx.is_closed() {
                    break;
                }
                if let Err(error) = protocol.validate_trusted_request(&request) {
                    send_error(&events, HttpSessionError::Protocol(error)).await;
                    return;
                }
                if let Some(input) = inputs.of_request(&request) {
                    input.terminal = true;
                }
                if let Err(error) = inputs.retain(request.clone(), None, &limits) {
                    send_error(&events, error).await;
                    return;
                }
                if request_tx.send(request).await.is_err() {
                    debug!(
                        reason = "disposal_send_closed",
                        "HTTP session drains remaining responses"
                    );
                }
            }
            let can_read_input = inputs.can_read(&limits) || inputs.all_terminal();
            // Nobody receives the events of a connection that is gone, so they are discarded.
            let discard_events = owner == SessionOwner::Connection && events.sender.is_closed();
            tokio::select! {
                _ = events.closed(), if owner == SessionOwner::Connection && !discard_events => {
                    continue;
                }
                _ = async {
                    tokio::select! {
                        _ = cancelled.cancelled() => {},
                        _ = events.closed() => { cancelled.cancel(); },
                    }
                }, if owner == SessionOwner::Exchange => {
                    commands.close();
                    controls.close();
                    cancel_and_drain(
                        &mut inputs, &mut output, &mut protocol, &request_tx,
                        &mut responses, epoch, &completed,
                    ).await;
                    return;
                }
                response = async {
                    let permit = if discard_events {
                        None
                    } else {
                        match events.sender.clone().reserve_owned().await {
                            Ok(permit) => Some(permit),
                            // Owner drop must go through its own branch, not detach.
                            Err(_) => std::future::pending().await,
                        }
                    };
                    (permit, responses.next().await)
                } => {
                    let (permit, response) = response;
                    let Some(response) = response else {
                        debug!(reason = "response_eof", "HTTP session requires reattachment");
                        continue 'attempts;
                    };
                    let response = match response {
                        Ok(response) => response,
                        Err(error) => {
                            debug!(reason = "response_error", error = %error, "HTTP session requires reattachment");
                            continue 'attempts;
                        }
                    };
                    if response.encoded_len() > limits.max_event_bytes {
                        send_error(&events, HttpSessionError::RetainedInputLimit).await;
                        return;
                    }
                    if let Err(error) = protocol.validate_response(&response) {
                        send_error(&events, HttpSessionError::Protocol(error)).await;
                        return;
                    }
                    match response.response.unwrap() {
                        invocation_response::Response::InputAck(ack) => {
                            if let Ok(input) = inputs.stream_mut(ack.transport_stream_id)
                                && input.acknowledge(ack.highest_contiguous_sequence)
                            {
                                recovery.progressed();
                            }
                        }
                        invocation_response::Response::OutputItem(item) => {
                            recovery.progressed();
                            let id = uuid_pair(item.durable_stream_id.as_ref().unwrap());
                            output.observe(item.transport_stream_id, id, item.durable_offset.clone());
                            if output.pending_disposals.contains(&item.transport_stream_id) {
                                continue;
                            }
                            deliver(permit, HttpSessionEvent::OutputItem(item));
                        }
                        invocation_response::Response::StreamEnd(end) => {
                            match end.direction() {
                                StreamDirection::Input => {
                                    if let Ok(input) = inputs.stream_mut(end.transport_stream_id) {
                                        if !input.terminal || !input.retained.is_empty() {
                                            recovery.progressed();
                                        }
                                        input.terminal = true;
                                        input.clear();
                                    }
                                }
                                StreamDirection::Output => {
                                    let id = uuid_pair(end.durable_stream_id.as_ref().unwrap());
                                    if output.terminal(end.transport_stream_id, id, end.durable_offset.clone()) {
                                        recovery.progressed();
                                    }
                                    if let Some(stream_terminal::Terminal::Failed(error)) = end.outcome.as_ref().and_then(|outcome| outcome.terminal.as_ref()) {
                                        let diagnostic = match error.error.as_ref() {
                                            Some(stream_error::Error::Trapped(message)
                                                | stream_error::Error::Interrupted(message)
                                                | stream_error::Error::ResourceExhausted(message)) => message.as_str(),
                                            Some(stream_error::Error::Failed(_)) => "declared stream failure",
                                            Some(stream_error::Error::Cancelled(_)) => "invocation cancelled",
                                            Some(stream_error::Error::Abandoned(_)) => "producer abandoned",
                                            None => unreachable!("response validation rejects missing stream errors"),
                                        };
                                        tracing::warn!(
                                            transport_stream_id = end.transport_stream_id,
                                            error = diagnostic,
                                            "HTTP response stream producer failed"
                                        );
                                    }
                                }
                                _ => {
                                    send_error(&events, HttpSessionError::Protocol("unknown terminal direction".into())).await;
                                    return;
                                }
                            }
                            deliver(permit, HttpSessionEvent::StreamEnd(Box::new(end)));
                        }
                        invocation_response::Response::Result(result) => {
                            output.discover_result_streams(&result.new_stream_mappings);
                            if let Some(expected) = &output.result_value {
                                if expected != &result.result {
                                    send_error(&events, HttpSessionError::Protocol("resumed result changed".into())).await;
                                    return;
                                }
                                continue;
                            }
                            recovery.progressed();
                            output.result_value = Some(result.result.clone());
                            deliver(permit, HttpSessionEvent::Result(Box::new(result)));
                        }
                        invocation_response::Response::Finished(finished) => {
                            record_completion(&finished, &completed);
                            deliver(permit, HttpSessionEvent::Finished(finished));
                            return;
                        }
                        invocation_response::Response::AttachmentRevoked(_) => {
                            debug!(reason = "attachment_revoked", "HTTP session requires reattachment");
                            continue 'attempts;
                        }
                        invocation_response::Response::Accepted(_) | invocation_response::Response::Ready(_) | invocation_response::Response::Rejected(_) => unreachable!(),
                    }
                }
                command = async {
                    tokio::select! {
                        biased;
                        command = controls.recv(), if controls_open => {
                            if command.is_none() { controls_open = false; }
                            command
                        },
                        command = commands.recv(), if commands_open && can_read_input => {
                            if command.is_none() { commands_open = false; }
                            command
                        },
                        else => std::future::pending().await,
                    }
                }, if !request_tx.is_closed() => {
                    let Some(command) = command else {
                        continue;
                    };
                    let prepared = match command.prepare(&mut inputs, &mut output, epoch) {
                        Ok(Some(prepared)) => prepared,
                        Ok(None) => continue,
                        Err(error) => {
                            send_error(&events, error).await;
                            return;
                        }
                    };
                    let request = match inputs.of_request(&prepared.request) {
                        Some(input) => input.with_attachment(prepared.request, epoch),
                        // An output cancellation names its durable stream already.
                        None => prepared.request,
                    };
                    if let Err(error) = protocol.validate_trusted_request(&request) {
                        send_error(&events, HttpSessionError::Protocol(error)).await;
                        return;
                    }
                    if let Err(error) = inputs.retain(request.clone(), prepared.credits, &limits) {
                        send_error(&events, error).await;
                        return;
                    }
                    if request_tx.send(request).await.is_err() {
                        debug!(reason = "command_send_closed", "HTTP session drains remaining responses");
                    }
                }
            }
        }
    }
}

fn record_completion(finished: &InvocationSessionCompletion, completed: &AtomicBool) {
    completed.store(true, Ordering::Release);
    if let Some(invocation_session_completion::Outcome::Failure(failure)) = &finished.outcome {
        tracing::warn!(
            kind = failure.kind,
            code = %failure.code,
            error = %failure.message,
            worker_error = ?failure.worker_error,
            "HTTP invocation session finished with failure"
        );
    }
    let category = match finished.outcome {
        Some(invocation_session_completion::Outcome::Success(_)) => "success",
        _ => "invocation_failure",
    };
    debug!(category, "HTTP session terminated");
    crate::metrics::record_http_session_terminal_cause(category);
}

async fn cancel_and_drain(
    inputs: &mut InputStreams,
    output: &mut OutputProgress,
    protocol: &mut InvocationSessionState,
    requests: &mpsc::Sender<InvocationRequest>,
    responses: &mut InvocationResponseStream,
    epoch: u64,
    completed: &AtomicBool,
) {
    // Transport EOF only detaches. Send explicit stream terminals while this attachment
    // is alive, then drain their delivery within the owner's cleanup timeout.
    let mut cancellations = settled_input_disposals(inputs, epoch);
    for (&stream_id, &durable_id) in &output.controls {
        if !output.terminals.contains(&durable_id) && !output.pending_disposals.contains(&stream_id)
        {
            cancellations.push(output_cancel_request(stream_id, durable_id, epoch));
        }
    }
    for request in cancellations {
        if protocol.validate_trusted_request(&request).is_err()
            || requests.send(request).await.is_err()
        {
            return;
        }
    }
    while let Some(Ok(response)) = responses.next().await {
        if protocol.validate_response(&response).is_err() {
            return;
        }
        match response.response {
            Some(invocation_response::Response::InputAck(ack)) => {
                if let Ok(input) = inputs.stream_mut(ack.transport_stream_id) {
                    input.acknowledge(ack.highest_contiguous_sequence);
                }
            }
            Some(invocation_response::Response::StreamEnd(end))
                if end.direction() == StreamDirection::Input =>
            {
                if let Ok(input) = inputs.stream_mut(end.transport_stream_id) {
                    input.terminal = true;
                    input.clear();
                }
            }
            Some(invocation_response::Response::Result(result)) => {
                // The guest may return its output after the HTTP owner has gone.
                for (stream_id, durable_id) in
                    output.discover_result_streams(&result.new_stream_mappings)
                {
                    let request = output_cancel_request(stream_id, durable_id, epoch);
                    if protocol.validate_trusted_request(&request).is_err()
                        || requests.send(request).await.is_err()
                    {
                        return;
                    }
                }
            }
            Some(invocation_response::Response::Finished(_)) => {
                completed.store(true, Ordering::Release);
                return;
            }
            _ => {}
        }
        // An ACK may already have left the executor before we observe it.
        // Only cancel at a sequence both peers have acknowledged.
        for request in settled_input_disposals(inputs, epoch) {
            if protocol.validate_trusted_request(&request).is_err()
                || requests.send(request).await.is_err()
            {
                return;
            }
        }
    }
}

/// Ends each open input stream whose sent frames are all acknowledged, and returns the requests
/// that say so to the executor.
fn settled_input_disposals(inputs: &mut InputStreams, epoch: u64) -> Vec<InvocationRequest> {
    inputs
        .iter_mut()
        .filter(|(_, input)| !input.terminal && input.retained.is_empty())
        .map(|(stream_id, input)| {
            input.terminal = true;
            disposal_request(stream_id, input, epoch)
        })
        .collect()
}

pub(super) fn validate_prepared_start(start: &InvocationStart) -> Result<(), HttpSessionError> {
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(start.clone())),
    };
    InvocationSessionState::default()
        .validate_trusted_request(&request)
        .map_err(HttpSessionError::InvalidStart)?;
    let prepared = start.request_key.clone().ok_or_else(|| {
        HttpSessionError::InvalidStart("prepared start is missing request_key".into())
    })?;
    InvocationRequestKey::try_from(prepared).map_err(HttpSessionError::InvalidStart)?;
    Ok(())
}

/// Whether `current` is an acceptance of the attachment that `expected` describes. A queued
/// acceptance has no component revision yet, so the acceptance after it names the first one.
fn continues(expected: &InvocationAccepted, current: &InvocationAccepted, epoch_step: u64) -> bool {
    current.agent_id == expected.agent_id
        && (expected.component_revision.is_none()
            || current.component_revision == expected.component_revision)
        && current.callee_fingerprint == expected.callee_fingerprint
        && current.attachment_id == expected.attachment_id
        && current.epoch == expected.epoch + epoch_step
}

fn accepted_identity(
    accepted: &InvocationAccepted,
) -> Result<(OwnedAgentId, InvocationId), HttpSessionError> {
    let agent: AgentId = accepted
        .agent_id
        .ok_or_else(|| HttpSessionError::Protocol("acceptance has no agent".into()))?
        .try_into()
        .map_err(HttpSessionError::Protocol)?;
    let environment_id: EnvironmentId = accepted
        .environment_id
        .ok_or_else(|| HttpSessionError::Protocol("acceptance has no environment".into()))?
        .try_into()
        .map_err(HttpSessionError::Protocol)?;
    let key = accepted
        .idempotency_key
        .ok_or_else(|| HttpSessionError::Protocol("acceptance has no key".into()))?;
    Ok((OwnedAgentId::new(environment_id, &agent), key.into()))
}

fn make_resume(
    accepted: &InvocationAccepted,
    cursors: &HashMap<(u64, u64), Vec<u8>>,
    caller: Option<golem_api_grpc::proto::golem::component::Caller>,
) -> ResumeAttach {
    let mut cursors = cursors
        .iter()
        .map(|(&(high_bits, low_bits), offset)| StreamCursor {
            stream_id: Some(golem_schema::proto::golem::common::Uuid {
                high_bits,
                low_bits,
            }),
            last_observed_offset: Some(offset.clone()),
        })
        .collect::<Vec<_>>();
    cursors.sort_by_key(|cursor| uuid_pair(cursor.stream_id.as_ref().unwrap()));
    ResumeAttach {
        idempotency_key: accepted.idempotency_key,
        agent_id: accepted.agent_id,
        environment_id: accepted.environment_id,
        attachment_id: accepted.attachment_id,
        attempt_id: Some(uuid::Uuid::new_v4().into()),
        expected_callee_fingerprint: accepted.callee_fingerprint,
        expected_epoch: accepted.epoch,
        operation: ResumeOperation::Resume as i32,
        cursors,
        auth_ctx: None,
        caller,
    }
}

fn disposal_request(stream_id: u64, input: &InputProgress, epoch: u64) -> InvocationRequest {
    let request = InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: stream_id,
            producer_sequence: input.next_sequence,
            direction: StreamDirection::Input as i32,
            outcome: Some(
                StreamTerminal::Failed(StreamError::Interrupted("HTTP input disposed".into()))
                    .try_into()
                    .expect("input cancellation has no capabilities"),
            ),
            authored_by: StreamTerminalAuthor::Guest as i32,
            durable_stream_id: None,
            epoch: 0,
            durable_offset: Vec::new(),
        })),
    };
    input.with_attachment(request, epoch)
}

pub(super) fn output_cancel_request(
    stream_id: u64,
    durable_id: (u64, u64),
    epoch: u64,
) -> InvocationRequest {
    InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: stream_id,
            producer_sequence: 0,
            direction: StreamDirection::Output as i32,
            outcome: Some(
                StreamTerminal::ConsumerCancelled { details: None }
                    .try_into()
                    .expect("consumer cancellation has no capabilities"),
            ),
            authored_by: StreamTerminalAuthor::Guest as i32,
            durable_stream_id: Some(golem_schema::proto::golem::common::Uuid {
                high_bits: durable_id.0,
                low_bits: durable_id.1,
            }),
            epoch,
            durable_offset: Vec::new(),
        })),
    }
}

pub(super) fn request_end_sequence(request: &InvocationRequest) -> u64 {
    match request.request.as_ref() {
        Some(invocation_request::Request::InputItem(item)) => {
            item.sequence
                + match item.payload.as_ref() {
                    Some(input_stream_item::Payload::PackedU8(bytes)) => bytes.len() as u64,
                    _ => 1,
                }
                - 1
        }
        Some(invocation_request::Request::StreamEnd(end)) => end.producer_sequence,
        _ => 0,
    }
}

pub(super) fn uuid_pair(uuid: &golem_schema::proto::golem::common::Uuid) -> (u64, u64) {
    (uuid.high_bits, uuid.low_bits)
}

fn deliver(permit: Option<mpsc::OwnedPermit<HttpSessionEvent>>, event: HttpSessionEvent) {
    if let Some(permit) = permit {
        permit.send(event);
    }
}

async fn send_event(
    events: &SessionOutput,
    cancelled: &CancellationToken,
    event: HttpSessionEvent,
) -> bool {
    tokio::select! { biased; _ = cancelled.cancelled() => false, result = events.send(event) => result.is_ok() }
}

async fn send_error(events: &SessionOutput, error: HttpSessionError) {
    let _ = events.try_send(HttpSessionEvent::Error(error));
}
