// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use golem_api_grpc::invocation_session_protocol::oplog_read_failure;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InputStreamItem, InvocationAccepted, InvocationRequest, ResumeAttach,
    StreamDirection, StreamEnd, StreamMappingRole, StreamTerminalAuthor, invocation_request,
    invocation_session_result,
};
use golem_api_grpc::proto::golem::worker::{
    InvocationRejected, InvocationRejectionReason, input_stream_item,
};
use golem_common::model::durable_stream::{StreamError, StreamTerminal};
use golem_schema::proto::golem::schema::{ListValue, SchemaValue, schema_value};
use prost::Message;
use std::collections::{HashMap, HashSet, VecDeque};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

use super::driver::{output_cancel_request, request_end_sequence, uuid_pair};
use super::{HttpSessionError, HttpSessionLimits, INPUT_STREAM_ID};
pub(super) struct InputCredits {
    pub(super) _bytes: OwnedSemaphorePermit,
    pub(super) _frame: OwnedSemaphorePermit,
}

pub(super) enum Command {
    Input(Vec<u8>, InputCredits),
    InputEof(InputCredits),
    InputIdleFailure(InputCredits),
    DisposeInput,
    DisposeOutput { stream_id: u64 },
}

pub(super) struct PreparedCommand {
    pub(super) request: InvocationRequest,
    pub(super) credits: Option<InputCredits>,
}

impl Command {
    pub(super) fn prepare(
        self,
        input: &mut InputProgress,
        output: &mut OutputProgress,
        epoch: u64,
    ) -> Result<Option<PreparedCommand>, HttpSessionError> {
        let (request, credits) = match self {
            Self::Input(bytes, credits) => {
                if input.terminal || input.disposal_pending {
                    return Ok(None);
                }
                let sequence = input.next_sequence;
                input.next_sequence += 1;
                let item = InputStreamItem {
                    transport_stream_id: INPUT_STREAM_ID,
                    sequence,
                    payload: Some(input_stream_item::Payload::Value(SchemaValue {
                        value: Some(schema_value::Value::ListValue(ListValue {
                            elements: bytes
                                .into_iter()
                                .map(|byte| SchemaValue {
                                    value: Some(schema_value::Value::U8Value(byte as u32)),
                                })
                                .collect(),
                        })),
                    })),
                    durable_stream_id: None,
                    epoch: 0,
                };
                (
                    InvocationRequest {
                        request: Some(invocation_request::Request::InputItem(item)),
                    },
                    Some(credits),
                )
            }
            Self::InputEof(credits) => {
                let Some(request) =
                    input_end(input, StreamTerminal::Finished, StreamTerminalAuthor::Guest)
                else {
                    return Ok(None);
                };
                (request, Some(credits))
            }
            // A stalled request body fails the input stream; it does not interrupt the invocation.
            Self::InputIdleFailure(credits) => {
                let Some(request) = input_end(
                    input,
                    StreamTerminal::Failed(StreamError::Interrupted(
                        "HTTP request body idle timeout".into(),
                    )),
                    StreamTerminalAuthor::Host,
                ) else {
                    return Ok(None);
                };
                (request, Some(credits))
            }
            Self::DisposeInput => {
                if !input.terminal {
                    input.disposal_pending = true;
                }
                return Ok(None);
            }
            Self::DisposeOutput { stream_id } => {
                let durable_id = *output.controls.get(&stream_id).ok_or_else(|| {
                    HttpSessionError::Protocol(format!("output stream {stream_id} is unknown"))
                })?;
                if output.terminals.contains(&durable_id)
                    || !output.pending_disposals.insert(stream_id)
                {
                    return Ok(None);
                }
                (output_cancel_request(stream_id, durable_id, epoch), None)
            }
        };
        Ok(Some(PreparedCommand { request, credits }))
    }
}

fn input_end(
    input: &mut InputProgress,
    terminal: StreamTerminal,
    author: StreamTerminalAuthor,
) -> Option<InvocationRequest> {
    if input.terminal || input.disposal_pending {
        return None;
    }
    input.terminal = true;
    Some(InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: INPUT_STREAM_ID,
            producer_sequence: input.next_sequence,
            direction: StreamDirection::Input as i32,
            authored_by: author as i32,
            outcome: Some(
                terminal
                    .try_into()
                    .expect("HTTP input terminal has no capabilities"),
            ),
            durable_stream_id: None,
            epoch: 0,
            durable_offset: Vec::new(),
        })),
    })
}

pub(super) struct RetainedInput {
    pub(super) request: InvocationRequest,
    encoded_bytes: usize,
    end_sequence: u64,
    _permit: Option<InputCredits>,
}

pub(super) struct AcceptedIdentity {
    pub(super) accepted: InvocationAccepted,
    pub(super) input_mapping: DurableStreamMapping,
}

#[derive(Default)]
pub(super) struct InputProgress {
    pub(super) retained: VecDeque<RetainedInput>,
    pub(super) retained_bytes: usize,
    pub(super) next_sequence: u64,
    pub(super) terminal: bool,
    pub(super) disposal_pending: bool,
}

impl InputProgress {
    pub(super) fn can_read(&self, limits: &HttpSessionLimits) -> bool {
        self.retained.len() < limits.retained_input_frames
            && self.retained_bytes < limits.retained_input_bytes
    }

    pub(super) fn acknowledge(&mut self, sequence: u64) {
        while self
            .retained
            .front()
            .is_some_and(|frame| frame.end_sequence <= sequence)
        {
            self.retained_bytes -= self.retained.pop_front().unwrap().encoded_bytes;
        }
    }

    pub(super) fn clear(&mut self) {
        self.retained.clear();
        self.retained_bytes = 0;
    }

    pub(super) fn apply_high_water(&mut self, mapping: &DurableStreamMapping) {
        if self.disposal_pending {
            self.terminal = mapping
                .high_water
                .as_ref()
                .is_some_and(|water| water.terminal);
        }
        if let Some(high_water) = mapping.high_water.as_ref() {
            if high_water.terminal {
                self.terminal = true;
                self.clear();
            }
            self.acknowledge(high_water.highest_contiguous_sequence);
        }
    }

    pub(super) fn retain(
        &mut self,
        request: InvocationRequest,
        permit: Option<InputCredits>,
        limits: &HttpSessionLimits,
    ) -> Result<(), HttpSessionError> {
        if permit.is_some() && self.retained.len() >= limits.retained_input_frames {
            return Err(HttpSessionError::RetainedInputLimit);
        }
        let retain = permit.is_some()
            || matches!(
                request.request,
                Some(invocation_request::Request::StreamEnd(ref end)) if end.direction() == StreamDirection::Input
            );
        if retain {
            let encoded_bytes = request.encoded_len();
            self.retained.push_back(RetainedInput {
                end_sequence: request_end_sequence(&request),
                request,
                encoded_bytes,
                _permit: permit,
            });
            self.retained_bytes += encoded_bytes;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct OutputProgress {
    pub(super) cursors: HashMap<(u64, u64), Vec<u8>>,
    pub(super) controls: HashMap<u64, (u64, u64)>,
    pub(super) terminals: HashSet<(u64, u64)>,
    pub(super) pending_disposals: HashSet<u64>,
    pub(super) result_value: Option<Option<invocation_session_result::Result>>,
}

impl OutputProgress {
    pub(super) fn observe(&mut self, stream_id: u64, durable_id: (u64, u64), offset: Vec<u8>) {
        self.cursors.insert(durable_id, offset);
        self.controls.insert(stream_id, durable_id);
    }

    pub(super) fn terminal(&mut self, stream_id: u64, durable_id: (u64, u64), offset: Vec<u8>) {
        self.observe(stream_id, durable_id, offset);
        self.terminals.insert(durable_id);
        self.pending_disposals.remove(&stream_id);
    }

    pub(super) fn discover_result_streams(
        &mut self,
        mappings: &[DurableStreamMapping],
    ) -> Vec<(u64, (u64, u64))> {
        let mut discovered = Vec::new();
        for mapping in mappings {
            if mapping.role() == StreamMappingRole::Output
                && let Some(id) = mapping
                    .handle
                    .as_ref()
                    .and_then(|handle| handle.stream_id.as_ref())
            {
                let id = uuid_pair(id);
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    self.controls.entry(mapping.transport_stream_id)
                {
                    entry.insert(id);
                    discovered.push((mapping.transport_stream_id, id));
                }
            }
        }
        discovered
    }
}

#[derive(Default)]
pub(super) struct RecoveryProgress {
    pub(super) deadline: Option<Instant>,
    pub(super) started: Option<Instant>,
    pub(super) attempts: usize,
    /// The executor may commit this attempt before its acceptance reaches us. Transport loss is
    /// therefore ambiguous: replay the exact request until an acceptance or definite rejection.
    pub(super) pending: Option<ResumeAttach>,
}

/// An executor answer that ends the right of the worker service to clean up the invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExecutorEnd {
    /// The executor finished the session with a success or a failure.
    Finished,
    /// The executor refused the session because it cannot read the history of the agent for a
    /// time. The refusal does not end the invocation, and it is not an outcome.
    ReadRefused,
}

impl ExecutorEnd {
    /// The end that `rejected` reports. The executor reports a refused oplog read as an
    /// internal rejection whose worker error carries a typed read that failed for a time, also
    /// inside a failed resume. Other rejections do not end the right to clean up.
    pub(super) fn of_rejection(rejected: &InvocationRejected) -> Option<Self> {
        let read_refused = rejected
            .worker_error
            .as_ref()
            .and_then(oplog_read_failure)
            .is_some();
        (rejected.reason() == InvocationRejectionReason::Internal && read_refused)
            .then_some(Self::ReadRefused)
    }
}

/// A change that the session reports to its cleanup authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CleanupSignal {
    /// The executor ended the session.
    End(ExecutorEnd),
    /// The executor refused a Resume because it cannot read the history for a time.
    ReadRefusal,
    /// The executor accepted a Resume.
    Accepted,
}

/// The phase of the right of the worker service to cancel the invocation and interrupt the agent
/// when the session ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CleanupPhase {
    /// The session may clean up.
    #[default]
    Open,
    /// A Resume refused on an unreadable oplog holds the right until a later Resume is accepted.
    Suspended,
    /// The first executor end closed the right for good.
    Ended(ExecutorEnd),
}

impl CleanupPhase {
    /// The only transition of the phase. The first executor end closes the right, also while it
    /// is suspended, and nothing reopens it. A read refusal suspends an open right, and an
    /// acceptance reopens only a suspended right.
    pub(super) fn next(self, signal: CleanupSignal) -> Self {
        match (self, signal) {
            (Self::Ended(end), _) => Self::Ended(end),
            (_, CleanupSignal::End(end)) => Self::Ended(end),
            (Self::Open | Self::Suspended, CleanupSignal::ReadRefusal) => Self::Suspended,
            (Self::Open | Self::Suspended, CleanupSignal::Accepted) => Self::Open,
        }
    }
}

/// The right of the worker service to cancel the invocation and interrupt the agent when the
/// session ends, shared by the session driver and the task that cleans up.
#[derive(Default)]
pub(super) struct CleanupAuthority(std::sync::Mutex<CleanupPhase>);

impl CleanupAuthority {
    pub(super) fn signal(&self, signal: CleanupSignal) {
        let mut phase = self.0.lock().unwrap();
        *phase = phase.next(signal);
    }

    fn phase(&self) -> CleanupPhase {
        *self.0.lock().unwrap()
    }

    pub(super) fn grants_cleanup(&self) -> bool {
        self.phase() == CleanupPhase::Open
    }

    pub(super) fn finished(&self) -> bool {
        self.phase() == CleanupPhase::Ended(ExecutorEnd::Finished)
    }
}
