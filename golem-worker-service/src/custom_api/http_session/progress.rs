// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use golem_api_grpc::proto::golem::worker::input_stream_item;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InputStreamItem, InvocationAccepted, InvocationRequest, ResumeAttach,
    StreamDirection, StreamEnd, StreamMappingRole, StreamTerminalAuthor, invocation_request,
    invocation_session_result,
};
use golem_common::model::durable_stream::StreamTerminal;
use golem_schema::proto::golem::schema::SchemaValue;
use prost::Message;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque, btree_map};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Duration, Instant};
use tracing::debug;

use super::driver::{output_cancel_request, request_end_sequence, uuid_pair};
use super::{HttpSessionError, HttpSessionLimits};
pub(super) struct InputCredits {
    pub(super) _bytes: OwnedSemaphorePermit,
    pub(super) _frame: OwnedSemaphorePermit,
}

pub(super) enum Command {
    Item {
        stream_id: u64,
        value: SchemaValue,
        credits: InputCredits,
    },
    End {
        stream_id: u64,
        terminal: StreamTerminal,
        author: StreamTerminalAuthor,
        credits: InputCredits,
    },
    DisposeInput {
        stream_id: u64,
    },
    DisposeOutput {
        stream_id: u64,
    },
}

pub(super) struct PreparedCommand {
    pub(super) request: InvocationRequest,
    pub(super) credits: Option<InputCredits>,
}

impl Command {
    pub(super) fn prepare(
        self,
        inputs: &mut InputStreams,
        output: &mut OutputProgress,
        epoch: u64,
    ) -> Result<Option<PreparedCommand>, HttpSessionError> {
        let (request, credits) = match self {
            Self::Item {
                stream_id,
                value,
                credits,
            } => {
                let input = inputs.stream_mut(stream_id)?;
                if input.terminal || input.disposal_pending {
                    return Ok(None);
                }
                let sequence = input.next_sequence;
                input.next_sequence += 1;
                let item = InputStreamItem {
                    transport_stream_id: stream_id,
                    sequence,
                    payload: Some(input_stream_item::Payload::Value(value)),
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
            Self::End {
                stream_id,
                terminal,
                author,
                credits,
            } => {
                let input = inputs.stream_mut(stream_id)?;
                let Some(request) = input_end(stream_id, input, terminal, author) else {
                    return Ok(None);
                };
                (request, Some(credits))
            }
            Self::DisposeInput { stream_id } => {
                let input = inputs.stream_mut(stream_id)?;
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
    stream_id: u64,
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
            transport_stream_id: stream_id,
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

/// The input streams of a session by transport stream ID. The retention limits cover all of them
/// together.
#[derive(Default)]
pub struct InputStreams(BTreeMap<u64, InputProgress>);

impl InputStreams {
    /// Takes the input mappings of an acceptance. The first one names the input streams; a later
    /// one must name the same streams and says how much of each the executor has persisted. Returns
    /// whether that is more than the session knew.
    pub fn attach(&mut self, accepted: &InvocationAccepted) -> Result<bool, HttpSessionError> {
        let mappings = || {
            accepted
                .stream_mappings
                .iter()
                .filter(|mapping| mapping.role() == StreamMappingRole::Input)
        };
        if self.0.is_empty() {
            self.0 = mappings()
                .map(|mapping| {
                    (
                        mapping.transport_stream_id,
                        InputProgress {
                            mapping: mapping.clone(),
                            ..Default::default()
                        },
                    )
                })
                .collect();
        }
        let mut progressed = false;
        for (stream_id, input) in &mut self.0 {
            let mapping = mappings()
                .find(|mapping| mapping.transport_stream_id == *stream_id)
                .ok_or_else(|| {
                    HttpSessionError::Protocol("acceptance lost input mapping".into())
                })?;
            if mapping.handle != input.mapping.handle {
                return Err(HttpSessionError::Protocol(
                    "acceptance changed input handle".into(),
                ));
            }
            input.mapping = mapping.clone();
            progressed |= input.apply_high_water();
        }
        Ok(progressed)
    }

    pub fn stream_mut(&mut self, stream_id: u64) -> Result<&mut InputProgress, HttpSessionError> {
        self.0.get_mut(&stream_id).ok_or_else(|| {
            HttpSessionError::Protocol(format!("input stream {stream_id} is unknown"))
        })
    }

    /// The input stream that an input frame belongs to, or `None` for any other request.
    pub fn of_request(&mut self, request: &InvocationRequest) -> Option<&mut InputProgress> {
        let stream_id = match request.request.as_ref()? {
            invocation_request::Request::InputItem(item) => item.transport_stream_id,
            invocation_request::Request::StreamEnd(end)
                if end.direction() == StreamDirection::Input =>
            {
                end.transport_stream_id
            }
            _ => return None,
        };
        self.0.get_mut(&stream_id)
    }

    pub fn values(&self) -> btree_map::Values<'_, u64, InputProgress> {
        self.0.values()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (u64, &mut InputProgress)> {
        self.0.iter_mut().map(|(id, input)| (*id, input))
    }

    pub fn all_terminal(&self) -> bool {
        self.0.values().all(|input| input.terminal)
    }

    /// Whether every input has ended and the executor has acknowledged all of it.
    pub fn all_settled(&self) -> bool {
        self.0
            .values()
            .all(|input| input.terminal && input.retained.is_empty())
    }

    fn retained_frames(&self) -> usize {
        self.0.values().map(|input| input.retained.len()).sum()
    }

    pub fn can_read(&self, limits: &HttpSessionLimits) -> bool {
        self.retained_frames() < limits.retained_input_frames
            && self
                .0
                .values()
                .map(|input| input.retained_bytes)
                .sum::<usize>()
                < limits.retained_input_bytes
    }

    /// Keeps an input frame until the executor acknowledges it. Other requests are not kept.
    pub fn retain(
        &mut self,
        request: InvocationRequest,
        permit: Option<InputCredits>,
        limits: &HttpSessionLimits,
    ) -> Result<(), HttpSessionError> {
        let full = self.retained_frames() >= limits.retained_input_frames;
        let Some(input) = self.of_request(&request) else {
            return Ok(());
        };
        if permit.is_some() && full {
            return Err(HttpSessionError::RetainedInputLimit);
        }
        let encoded_bytes = request.encoded_len();
        input.retained.push_back(RetainedInput {
            end_sequence: request_end_sequence(&request),
            request,
            encoded_bytes,
            _permit: permit,
        });
        input.retained_bytes += encoded_bytes;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct InputProgress {
    mapping: DurableStreamMapping,
    pub(super) retained: VecDeque<RetainedInput>,
    pub(super) retained_bytes: usize,
    pub(super) next_sequence: u64,
    pub(super) terminal: bool,
    pub(super) disposal_pending: bool,
}

impl InputProgress {
    /// Addresses an input frame of this stream to the attachment of `epoch`.
    pub fn with_attachment(&self, mut request: InvocationRequest, epoch: u64) -> InvocationRequest {
        let durable_stream_id = self
            .mapping
            .handle
            .as_ref()
            .and_then(|handle| handle.stream_id);
        match request.request.as_mut() {
            Some(invocation_request::Request::InputItem(item)) => {
                item.durable_stream_id = durable_stream_id;
                item.epoch = epoch;
            }
            Some(invocation_request::Request::StreamEnd(end))
                if end.direction() == StreamDirection::Input =>
            {
                end.durable_stream_id = durable_stream_id;
                end.epoch = epoch;
            }
            _ => {}
        }
        request
    }

    /// Releases the frames up to `sequence`, and returns whether there were any.
    pub fn acknowledge(&mut self, sequence: u64) -> bool {
        let retained = self.retained.len();
        while self
            .retained
            .front()
            .is_some_and(|frame| frame.end_sequence <= sequence)
        {
            self.retained_bytes -= self.retained.pop_front().unwrap().encoded_bytes;
        }
        self.retained.len() < retained
    }

    pub(super) fn clear(&mut self) {
        self.retained.clear();
        self.retained_bytes = 0;
    }

    /// Applies what the executor has persisted, and returns whether it released a frame or ended the
    /// input.
    fn apply_high_water(&mut self) -> bool {
        let retained = self.retained.len();
        let ended = self.terminal;
        let high_water = self
            .mapping
            .high_water
            .as_ref()
            .map(|water| (water.terminal, water.highest_contiguous_sequence));
        if self.disposal_pending {
            self.terminal = high_water.is_some_and(|(terminal, _)| terminal);
        }
        if let Some((terminal, highest_contiguous_sequence)) = high_water {
            if terminal {
                self.terminal = true;
                self.clear();
            }
            self.acknowledge(highest_contiguous_sequence);
        }
        self.retained.len() < retained || (self.terminal && !ended)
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

    /// Records the end of an output stream, and returns whether it is new.
    pub fn terminal(&mut self, stream_id: u64, durable_id: (u64, u64), offset: Vec<u8>) -> bool {
        self.observe(stream_id, durable_id, offset);
        self.pending_disposals.remove(&stream_id);
        self.terminals.insert(durable_id)
    }

    /// Whether each output stream that the session knows has ended.
    pub fn all_ended(&self) -> bool {
        self.controls.values().all(|id| self.terminals.contains(id))
    }

    /// Marks each open output stream as disposed, and returns the requests that say so to the
    /// executor. A later attachment repeats them until the stream ends.
    pub fn dispose_open(&mut self, epoch: u64) -> Vec<InvocationRequest> {
        self.controls
            .iter()
            .filter(|(stream_id, durable_id)| {
                !self.terminals.contains(durable_id) && self.pending_disposals.insert(**stream_id)
            })
            .map(|(&stream_id, &durable_id)| output_cancel_request(stream_id, durable_id, epoch))
            .collect()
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

/// The recovery of a session whose attachment was lost.
#[derive(Default)]
pub(super) struct RecoveryProgress {
    /// When the session gives up. An acceptance alone does not move it, because an executor that
    /// loses each attachment that it accepts would otherwise be retried without an end.
    pub(super) deadline: Option<Instant>,
    pub(super) started: Option<Instant>,
    pub(super) attempts: usize,
    /// The executor may commit this attempt before its acceptance reaches us. Transport loss is
    /// therefore ambiguous: replay the exact request until an acceptance or definite rejection.
    pub(super) pending: Option<ResumeAttach>,
    /// When the executor accepted the current attachment.
    attached_at: Option<Instant>,
}

impl RecoveryProgress {
    /// The deadline of the recovery from the loss of the current attachment. An attachment that
    /// lasted for half of `window` was healthy even without traffic, so its loss starts a new one.
    /// The loss of a shorter one does not move the deadline.
    pub fn deadline_after_loss(&mut self, window: Duration) -> Instant {
        let healthy = self
            .attached_at
            .take()
            .is_some_and(|attached_at| attached_at.elapsed() >= window / 2);
        if healthy {
            self.deadline = None;
        }
        *self.deadline.get_or_insert_with(|| Instant::now() + window)
    }

    /// The executor accepted an attachment.
    pub fn attached(&mut self) {
        self.pending = None;
        self.attached_at.get_or_insert_with(Instant::now);
        let Some(started) = self.started.take() else {
            return;
        };
        crate::metrics::record_http_session_reattach_outcome("accepted", started.elapsed());
        debug!(
            attempts = self.attempts,
            outcome = "accepted",
            "HTTP session reattach finished"
        );
    }

    /// The session got something that it did not have before the loss.
    pub fn progressed(&mut self) {
        self.deadline = None;
    }
}
