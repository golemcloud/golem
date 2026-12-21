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

#[cfg(test)]
use super::AttachmentActivity;
use super::AttachmentTerminalState;
use super::{
    AcceptedAttachmentWriteEnd, Arc, AtomicBool, AtomicU64, AttachmentCharge, AttachmentMemory,
    AttachmentMode, AttachmentReservationOutcome, AttachmentState, AttachmentTrackingRollback,
    AttachmentWriteAcceptance, BTreeSet, ByteAttachment, ByteStreamCloseCause, ByteStreamFailure,
    MemoryGrant, Mutex, Notify, Ordering, PreparedAttachmentWrite, PreparedWriteContent,
    ProducerOperation, StreamWriteError, ToolAttachmentMetadata, ToolAttachmentModeMetadata,
    VecDeque, WritePlan, terminal_metadata,
};

impl ByteAttachment {
    pub(in crate::durable_host::tool) fn new(limit: usize, memory: AttachmentMemory) -> Arc<Self> {
        Arc::new(Self {
            limit,
            memory,
            charged_bytes: Arc::new(AtomicU64::new(0)),
            reconstruction_bytes: Arc::new(AtomicU64::new(0)),
            producer_operation: AtomicBool::new(false),
            state: Mutex::new(AttachmentState {
                identity: None,
                mode: AttachmentMode::Pending,
                chunks: VecDeque::new(),
                observed_writes: BTreeSet::new(),
                observed_terminal: None,
                buffered_bytes: 0,
                accepted_completion_bytes: 0,
                accepted_bytes: 0,
                delivered_bytes: 0,
                terminal: AttachmentTerminalState::Open,
                owner_fenced: false,
                producer_active: true,
                consumer_active: true,
                guest_watchers: 0,
                reader_waker: None,
            }),
            changed: Notify::new(),
            terminal_changed: Notify::new(),
        })
    }

    pub(super) fn discard(memory: AttachmentMemory) -> Arc<Self> {
        Arc::new(Self {
            limit: 0,
            memory,
            charged_bytes: Arc::new(AtomicU64::new(0)),
            reconstruction_bytes: Arc::new(AtomicU64::new(0)),
            producer_operation: AtomicBool::new(false),
            state: Mutex::new(AttachmentState {
                identity: None,
                mode: AttachmentMode::Discard,
                chunks: VecDeque::new(),
                observed_writes: BTreeSet::new(),
                observed_terminal: None,
                buffered_bytes: 0,
                accepted_completion_bytes: 0,
                accepted_bytes: 0,
                delivered_bytes: 0,
                terminal: AttachmentTerminalState::Open,
                owner_fenced: false,
                producer_active: true,
                consumer_active: false,
                guest_watchers: 0,
                reader_waker: None,
            }),
            changed: Notify::new(),
            terminal_changed: Notify::new(),
        })
    }

    pub(super) fn begin_producer_operation(
        self: &Arc<Self>,
    ) -> Result<ProducerOperation, StreamWriteError> {
        self.producer_operation
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ProducerOperation(self.clone()))
            .map_err(|_| StreamWriteError::ConcurrentOperation)
    }

    pub(super) fn configure(&self, mode: AttachmentMode) -> bool {
        let reader = {
            let mut state = self.state.lock().unwrap();
            if !state.configure_mode(mode) {
                return false;
            }
            state.reader_waker.take()
        };
        tracing::debug!(attachment = ?(self as *const Self), ?mode, "configured tool attachment");
        self.changed.notify_waiters();
        if let Some(reader) = reader {
            reader.wake();
        }
        true
    }

    pub(super) async fn prepare_live_memory_accounting(&self) -> bool {
        let _activation = self.memory.live_activation.lock().await;
        if self.memory.tracking_enabled() {
            return true;
        }
        if self.memory.tracking_pending() {
            return self.memory.prepared_grant.lock().unwrap().is_some();
        }

        self.memory.begin_tracking();
        self.changed.notify_waiters();
        let mut rollback = AttachmentTrackingRollback {
            memory: &self.memory,
            changed: &self.changed,
            armed: true,
        };
        let mut grant = MemoryGrant::inert(0);
        loop {
            let historical_bytes = self.memory.historical_charges.bytes();
            if historical_bytes <= grant.bytes() {
                self.memory.prepare_grant(grant);
                rollback.disarm();
                return true;
            }
            let Some(additional) = self
                .memory
                .reserve_tracked(historical_bytes - grant.bytes())
                .await
            else {
                rollback.disarm();
                return false;
            };
            grant.merge(additional);
        }
    }

    pub(super) fn commit_live_memory_accounting(&self) {
        if self.memory.tracking_enabled() {
            return;
        }
        self.memory.commit_tracking();
        self.changed.notify_waiters();
    }

    pub(super) fn complete_rejected_live_memory_accounting(&self) {
        {
            let mut state = self.state.lock().unwrap();
            if matches!(
                state.mode,
                AttachmentMode::Pending | AttachmentMode::Live | AttachmentMode::CompletionStaged
            ) {
                state.chunks.clear();
                state.buffered_bytes = 0;
                state.accepted_completion_bytes = 0;
            }
        }
        let _ = self.select_terminal_with_origin(
            ByteStreamCloseCause::Failed(ByteStreamFailure::ResourceExhausted),
            true,
        );
        self.publish_no_body_terminal();
    }

    pub(super) fn publish_completion(&self) -> bool {
        let reader = {
            let mut state = self.state.lock().unwrap();
            if !state.publish_completion() {
                return false;
            }
            state.reader_waker.take()
        };
        self.changed.notify_waiters();
        if let Some(reader) = reader {
            reader.wake();
        }
        true
    }

    pub(super) fn publish_no_body_terminal(&self) -> bool {
        self.memory.abort_tracking();
        let reader = {
            let mut state = self.state.lock().unwrap();
            if !state.publish_no_body() {
                return false;
            }
            state.reader_waker.take()
        };
        self.changed.notify_waiters();
        if let Some(reader) = reader {
            reader.wake();
        }
        true
    }

    pub(super) fn select_terminal(
        &self,
        cause: ByteStreamCloseCause,
    ) -> Result<(), StreamWriteError> {
        self.select_terminal_with_origin(cause, false)
    }

    pub(super) fn select_terminal_with_origin(
        &self,
        cause: ByteStreamCloseCause,
        host_resource_exhausted: bool,
    ) -> Result<(), StreamWriteError> {
        let terminal = terminal_metadata(&cause);
        let reader = {
            let mut state = self.state.lock().unwrap();
            let consumer_cancelled = matches!(cause, ByteStreamCloseCause::ConsumerCancelled);
            if !state
                .terminal
                .select_local(cause, host_resource_exhausted)?
            {
                return Ok(());
            }
            if consumer_cancelled {
                state.chunks.clear();
                state.buffered_bytes = 0;
            }
            state.reader_waker.take()
        };
        tracing::debug!(
            attachment = ?(self as *const Self),
            ?terminal,
            host_resource_exhausted,
            "Selected tool attachment terminal"
        );
        self.changed.notify_waiters();
        self.terminal_changed.notify_waiters();
        if let Some(reader) = reader {
            reader.wake();
        }
        Ok(())
    }

    pub(super) fn fence_owner(&self) {
        self.memory.abort_tracking();
        let (reader, selected_terminal) = {
            let mut state = self.state.lock().unwrap();
            state.owner_fenced = true;
            state.chunks.clear();
            state.buffered_bytes = 0;
            let selected_terminal = state.terminal.fence();
            (state.reader_waker.take(), selected_terminal)
        };
        self.changed.notify_waiters();
        if selected_terminal {
            self.terminal_changed.notify_waiters();
        }
        tracing::debug!(
            attachment = ?(self as *const Self),
            selected_terminal,
            "Fenced tool attachment with owner generation"
        );
        if let Some(reader) = reader {
            reader.wake();
        }
    }

    pub(super) fn terminate_unconfigured(
        &self,
        cause: ByteStreamCloseCause,
    ) -> Result<bool, StreamWriteError> {
        let (reader, selected_terminal, result) = {
            let mut state = self.state.lock().unwrap();
            if state.mode != AttachmentMode::Pending || !state.chunks.is_empty() {
                return Ok(false);
            }
            let result = state.terminal.select_local(cause, false);
            let selected_terminal = matches!(result, Ok(true));
            let result = result.map(|_| ());
            state.prepare_terminal_only();
            (state.reader_waker.take(), selected_terminal, result)
        };
        self.changed.notify_waiters();
        if selected_terminal {
            self.terminal_changed.notify_waiters();
        }
        if let Some(reader) = reader {
            reader.wake();
        }
        result.map(|()| true)
    }

    pub(super) async fn write(
        self: &Arc<Self>,
        bytes: Vec<u8>,
        source_end: Option<AcceptedAttachmentWriteEnd>,
    ) -> Result<(), StreamWriteError> {
        let Some(mut prepared) = self.prepare_write(bytes).await? else {
            return Ok(());
        };
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match prepared.accept(std::convert::identity)? {
                AttachmentWriteAcceptance::Accepted(publication) => {
                    publication.publish(source_end);
                    return Ok(());
                }
                AttachmentWriteAcceptance::ResourceExhausted(prepared) => {
                    prepared.publish_local()?;
                    return Err(StreamWriteError::Closed(ByteStreamCloseCause::Failed(
                        ByteStreamFailure::ResourceExhausted,
                    )));
                }
                AttachmentWriteAcceptance::Discarded => return Ok(()),
                AttachmentWriteAcceptance::Retry => notified.as_mut().await,
            }
        }
    }

    pub(super) async fn prepare_write(
        self: &Arc<Self>,
        bytes: Vec<u8>,
    ) -> Result<Option<PreparedAttachmentWrite>, StreamWriteError> {
        let operation = self.begin_producer_operation()?;
        if bytes.is_empty() {
            return Ok(None);
        }

        let len = bytes.len();
        if len > self.limit {
            {
                let state = self.state.lock().unwrap();
                if let Some(cause) = state.terminal.selected_cause() {
                    return Err(StreamWriteError::Closed(cause));
                }
                if state.mode == AttachmentMode::Discard {
                    return Ok(None);
                }
            }
            return Ok(Some(PreparedAttachmentWrite {
                operation: Some(operation),
                content: Some(PreparedWriteContent::ResourceExhausted),
            }));
        }
        let bytes = bytes.into_boxed_slice().into_vec();
        let allocation_bytes = bytes.capacity();
        let charge = 'reserve: loop {
            let tracking_enabled = self.memory.tracking_enabled();
            let mut reservation = Box::pin(self.memory.reserve(allocation_bytes));
            let mut outcome = None;
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let plan = {
                    let state = self.state.lock().unwrap();
                    if let Some(cause) = state.terminal.selected_cause() {
                        return Err(StreamWriteError::Closed(cause));
                    }
                    let plan = match state.mode {
                        AttachmentMode::Discard => WritePlan::Discard,
                        AttachmentMode::Pending | AttachmentMode::Live => WritePlan::Accept,
                        AttachmentMode::CompletionStaged | AttachmentMode::CompletionPublished => {
                            if len > self.limit.saturating_sub(state.accepted_completion_bytes) {
                                WritePlan::ResourceExhausted
                            } else {
                                WritePlan::Accept
                            }
                        }
                        AttachmentMode::TerminalOnly => {
                            unreachable!("terminal-only attachments always have a terminal")
                        }
                    };
                    if matches!(plan, WritePlan::Accept) && self.memory.tracking_pending() {
                        WritePlan::Wait
                    } else {
                        plan
                    }
                };

                match plan {
                    WritePlan::Discard => return Ok(None),
                    WritePlan::ResourceExhausted => {
                        return Ok(Some(PreparedAttachmentWrite {
                            operation: Some(operation),
                            content: Some(PreparedWriteContent::ResourceExhausted),
                        }));
                    }
                    WritePlan::Accept => {}
                    WritePlan::Wait => {
                        drop(outcome);
                        drop(reservation);
                        notified.as_mut().await;
                        continue 'reserve;
                    }
                }
                if tracking_enabled != self.memory.tracking_enabled() {
                    continue 'reserve;
                }

                if let Some(outcome) = outcome.take() {
                    match outcome {
                        AttachmentReservationOutcome::Reserved(reservation) => {
                            break 'reserve AttachmentCharge::new(
                                reservation,
                                self.charged_bytes.clone(),
                            );
                        }
                        AttachmentReservationOutcome::Pending => continue 'reserve,
                        AttachmentReservationOutcome::Rejected => {
                            return Ok(Some(PreparedAttachmentWrite {
                                operation: Some(operation),
                                content: Some(PreparedWriteContent::ResourceExhausted),
                            }));
                        }
                    }
                }

                tokio::select! {
                    charge = reservation.as_mut() => outcome = Some(charge),
                    () = &mut notified => {}
                }
            }
        };

        Ok(Some(PreparedAttachmentWrite {
            operation: Some(operation),
            content: Some(PreparedWriteContent::Bytes { bytes, charge }),
        }))
    }

    pub(super) async fn wait_terminal(&self) -> ByteStreamCloseCause {
        loop {
            let notified = self.terminal_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let terminal = {
                let state = self.state.lock().unwrap();
                state.terminal.available_cause()
            };
            if let Some(cause) = terminal {
                return cause;
            }
            notified.as_mut().await;
        }
    }

    pub(super) fn consumer_cancel(&self) {
        let (reader, selected_terminal) = {
            let mut state = self.state.lock().unwrap();
            state.consumer_active = false;
            state.chunks.clear();
            state.buffered_bytes = 0;
            let selected_terminal = if !state.terminal.is_selected() {
                let _ = state
                    .terminal
                    .select_local(ByteStreamCloseCause::ConsumerCancelled, false);
                true
            } else {
                false
            };
            (state.reader_waker.take(), selected_terminal)
        };
        self.changed.notify_waiters();
        if selected_terminal {
            self.terminal_changed.notify_waiters();
        }
        if let Some(reader) = reader {
            reader.wake();
        }
    }

    pub(super) fn producer_abandon(&self) {
        let _ = self.select_terminal(ByteStreamCloseCause::Failed(ByteStreamFailure::Abandoned));
        self.state.lock().unwrap().producer_active = false;
        self.changed.notify_waiters();
    }

    pub(super) fn sanitize_failure(failure: ByteStreamFailure) -> ByteStreamFailure {
        match failure {
            ByteStreamFailure::Failed(_) => {
                ByteStreamFailure::Failed("stream producer failed".to_string())
            }
            other => other,
        }
    }

    #[cfg(test)]
    pub(super) fn activity(&self) -> AttachmentActivity {
        let state = self.state.lock().unwrap();
        AttachmentActivity {
            producer_active: state.producer_active,
            consumer_active: state.consumer_active,
            buffered_bytes: state.buffered_bytes,
            charged_bytes: self.charged_bytes.load(Ordering::Acquire),
        }
    }

    pub(super) fn metadata(&self) -> ToolAttachmentMetadata {
        let state = self.state.lock().unwrap();
        let terminal = state
            .terminal
            .selected_cause()
            .as_ref()
            .map(terminal_metadata);
        ToolAttachmentMetadata {
            mode: match state.mode {
                AttachmentMode::Pending => ToolAttachmentModeMetadata::Pending,
                AttachmentMode::Live => ToolAttachmentModeMetadata::Live,
                AttachmentMode::CompletionStaged => ToolAttachmentModeMetadata::CompletionStaged,
                AttachmentMode::CompletionPublished => {
                    ToolAttachmentModeMetadata::CompletionPublished
                }
                AttachmentMode::TerminalOnly => ToolAttachmentModeMetadata::TerminalOnly,
                AttachmentMode::Discard => ToolAttachmentModeMetadata::Discard,
            },
            capacity_bytes: self.limit,
            accepted_bytes: state.accepted_bytes,
            delivered_bytes: state.delivered_bytes,
            buffered_bytes: state.buffered_bytes,
            charged_bytes: self.charged_bytes.load(Ordering::Acquire),
            backpressured: matches!(state.mode, AttachmentMode::Live)
                && state.buffered_bytes >= self.limit
                && !state.terminal.is_selected()
                && state.producer_active
                && state.consumer_active,
            terminal_selected: state.terminal.is_selected(),
            terminal,
            owner_fenced: state.owner_fenced,
            host_resource_exhausted: state.terminal.host_resource_exhausted(),
            producer_operation_active: self.producer_operation.load(Ordering::Acquire),
            producer_active: state.producer_active,
            consumer_active: state.consumer_active,
        }
    }
}

pub(super) fn failure_eq(left: &ByteStreamFailure, right: &ByteStreamFailure) -> bool {
    match (left, right) {
        (ByteStreamFailure::Cancelled, ByteStreamFailure::Cancelled)
        | (ByteStreamFailure::Abandoned, ByteStreamFailure::Abandoned)
        | (ByteStreamFailure::ResourceExhausted, ByteStreamFailure::ResourceExhausted) => true,
        (ByteStreamFailure::Failed(left), ByteStreamFailure::Failed(right)) => left == right,
        _ => false,
    }
}

pub(super) fn close_cause_eq(left: &ByteStreamCloseCause, right: &ByteStreamCloseCause) -> bool {
    match (left, right) {
        (ByteStreamCloseCause::Finished, ByteStreamCloseCause::Finished)
        | (ByteStreamCloseCause::ConsumerCancelled, ByteStreamCloseCause::ConsumerCancelled) => {
            true
        }
        (ByteStreamCloseCause::Failed(left), ByteStreamCloseCause::Failed(right)) => {
            failure_eq(left, right)
        }
        _ => false,
    }
}
