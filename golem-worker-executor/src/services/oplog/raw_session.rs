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

use crate::durable_host::durable_stream::SessionError;
use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
use crate::services::stream_session_index::StreamSessionIndexService;
use golem_common::model::agent::{AgentMode, InvocationPayloadRef};
use golem_common::model::durable_stream::{StreamInvocationId, StreamSessionRecord};
use golem_common::model::oplog::{OplogEntry, OplogIndex, OplogPayload};
use golem_common::model::{AgentFingerprint, AgentId, DurableStreamSessionStatus, OwnedAgentId};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Actor-owned answers complete through the raw tip. Eviction affects only performance: a miss
/// reconstructs from the persisted per-session index and the actor's uncommitted buffer.
#[derive(Default)]
pub(super) struct RawSessionCache {
    entries: HashMap<StreamInvocationId, (Option<DurableStreamSessionStatus>, u64)>,
    clock: u64,
    payload_error: Option<Box<OplogReadError>>,
}

impl RawSessionCache {
    pub fn cached(
        &mut self,
        agent_id: &AgentId,
        key: &StreamInvocationId,
    ) -> Result<Option<Option<DurableStreamSessionStatus>>, SessionError> {
        if let Some(error) = self.payload_error.as_deref() {
            return Err(UnreadableOplog::new(agent_id, error.clone()).into());
        }
        self.clock += 1;
        Ok(self.entries.get_mut(key).map(|(status, accessed)| {
            *accessed = self.clock;
            status.clone()
        }))
    }

    pub async fn reconstruct(
        service: Option<&Arc<StreamSessionIndexService>>,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        committed: OplogIndex,
        buffer: &VecDeque<OplogEntry>,
        key: &StreamInvocationId,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        if key.callee_environment_id != id.environment_id || key.callee != id.agent_id {
            return Ok(None);
        }
        let service = service.ok_or("stream session index is not installed")?;
        let mut status = service
            .lookup_persisted(id, mode, fingerprint, committed, &key.idempotency_key)
            .await?;
        let mut pending = None;
        let mut pending_consumed = false;
        for (offset, entry) in buffer.iter().enumerate() {
            let index = OplogIndex::from_u64(committed.as_u64() + offset as u64 + 1);
            match entry {
                OplogEntry::PendingAgentInvocation { invocation_id, .. }
                    if *invocation_id == key.idempotency_key =>
                {
                    let request = InvocationPayloadRef::from_entry(entry).unwrap();
                    if let Some(status) = status.as_mut() {
                        status.apply_pending_request(index, &request);
                    }
                    pending = Some((index, request));
                    continue;
                }
                OplogEntry::AgentInvocationStarted { invocation_id, .. }
                | OplogEntry::CancelPendingInvocation { invocation_id, .. }
                    if *invocation_id == key.idempotency_key =>
                {
                    pending = None;
                    pending_consumed = true;
                    if let Some(status) = status.as_mut() {
                        status.consume_pending_request();
                    }
                    continue;
                }
                _ => {}
            }
            if let OplogEntry::AgentInvocationReturned { invocation_id, .. }
            | OplogEntry::AgentInvocationFinished { invocation_id, .. } = entry
            {
                if let Some(status) = status.as_mut() {
                    status.apply_invocation_result(index, *invocation_id);
                }
                continue;
            }
            if let Some(record) =
                record(index, entry).map_err(|error| UnreadableOplog::new(&id.agent_id, error))?
                && (matches!(record.as_ref(), StreamSessionRecord::ForkCut(_))
                    || record
                        .local_session_key()
                        .is_some_and(|idempotency_key| idempotency_key == &key.idempotency_key))
            {
                if let StreamSessionRecord::Attached(attached) = record.as_ref() {
                    let session = status.get_or_insert_with(Default::default);
                    if session.validated_initial_pending_invocation.is_none() {
                        if pending.is_none()
                            && !pending_consumed
                            && attached.pending_invocation_oplog_index <= committed
                        {
                            pending = service
                                .lookup_pending(
                                    id,
                                    mode,
                                    fingerprint,
                                    committed,
                                    &key.idempotency_key,
                                )
                                .await?;
                        }
                        if let Some((position, request)) = pending.take()
                            && position == attached.pending_invocation_oplog_index
                        {
                            session.apply_pending_request(position, &request);
                        }
                    }
                }
                apply(&mut status, index, &record);
            }
        }
        Ok(status.filter(|status| status.session_key.as_ref() == Some(&key.idempotency_key)))
    }

    pub fn insert(&mut self, key: StreamInvocationId, status: Option<DurableStreamSessionStatus>) {
        self.clock += 1;
        if self.entries.len() == 128 {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, accessed))| accessed)
                .unwrap()
                .0
                .clone();
            self.entries.remove(&oldest);
        }
        self.entries.insert(key, (status, self.clock));
    }

    pub fn apply_entry(&mut self, index: OplogIndex, entry: &OplogEntry) {
        if let OplogEntry::AgentInvocationStarted { invocation_id, .. }
        | OplogEntry::CancelPendingInvocation { invocation_id, .. } = entry
        {
            for (session, (status, _)) in &mut self.entries {
                if session.idempotency_key == *invocation_id
                    && let Some(status) = status
                {
                    status.consume_pending_request();
                }
            }
            return;
        }
        if let OplogEntry::PendingAgentInvocation {
            invocation_id: idempotency_key,
            ..
        } = entry
        {
            for (status, _) in self.entries.values_mut() {
                if status
                    .as_ref()
                    .and_then(|status| status.session_key.as_ref())
                    .is_some_and(|key| key == idempotency_key)
                {
                    status.as_mut().unwrap().apply_pending_request(
                        index,
                        &InvocationPayloadRef::from_entry(entry).unwrap(),
                    );
                }
            }
            return;
        }
        // The persisted index and the agent status fold record the result of a session's
        // invocation, so a cached status must too: replay compares it with the recorded result.
        if let OplogEntry::AgentInvocationReturned { invocation_id, .. }
        | OplogEntry::AgentInvocationFinished { invocation_id, .. } = entry
        {
            for status in self
                .entries
                .values_mut()
                .filter_map(|(status, _)| status.as_mut())
            {
                status.apply_invocation_result(index, *invocation_id);
            }
            return;
        }
        let record = match record(index, entry) {
            Ok(Some(record)) => record,
            Ok(None) => return,
            Err(error) => {
                self.payload_error = Some(Box::new(error));
                self.entries.clear();
                return;
            }
        };
        if matches!(record.as_ref(), StreamSessionRecord::ForkCut(_)) {
            self.entries.clear();
            return;
        }
        let Some(key) = record.local_session_key() else {
            return;
        };
        if matches!(
            record.as_ref(),
            StreamSessionRecord::Prepared(_) | StreamSessionRecord::Attached(_)
        ) {
            self.entries
                .retain(|session, (status, _)| status.is_some() || &session.idempotency_key != key);
        }
        // An uncached suffix is not a complete answer. The next lookup recovers its prefix.
        for (_, (status, _)) in self
            .entries
            .iter_mut()
            .filter(|(session, _)| &session.idempotency_key == key)
        {
            apply(status, index, &record);
        }
    }
}

fn apply(
    status: &mut Option<DurableStreamSessionStatus>,
    index: OplogIndex,
    record: &StreamSessionRecord,
) {
    if status.is_none() && matches!(record, StreamSessionRecord::Prepared(_)) {
        *status = Some(DurableStreamSessionStatus::default());
    }
    if let Some(status) = status {
        status.apply_record(index, record);
    }
}

fn record(
    index: OplogIndex,
    entry: &OplogEntry,
) -> Result<Option<Cow<'_, StreamSessionRecord>>, OplogReadError> {
    let OplogEntry::StreamSession { record, .. } = entry else {
        return Ok(None);
    };
    let source = OplogReadSource::Other("stream session buffer");
    Ok(Some(match record {
        OplogPayload::Inline(record) => Cow::Borrowed(record.as_ref()),
        OplogPayload::SerializedInline {
            cached: Some(record),
            ..
        }
        | OplogPayload::External {
            cached: Some(record),
            ..
        } => Cow::Borrowed(record.as_ref()),
        OplogPayload::SerializedInline {
            bytes,
            cached: None,
        } => Cow::Owned(golem_common::serialization::decode(bytes).map_err(|error| {
            OplogReadError::corruption(
                source,
                format!("cannot decode stream session record at oplog index {index}: {error}"),
            )
        })?),
        OplogPayload::External { cached: None, .. } => {
            return Err(OplogReadError::corruption(
                source,
                format!(
                    "uncached external stream session record at oplog index {index} cannot be folded"
                ),
            ));
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::{InvocationId, Timestamp};
    use test_r::test;
    use uuid::Uuid;

    #[test]
    fn a_cached_session_status_records_its_invocation_result() {
        let session: InvocationId = Uuid::from_u128(1).into();
        let other: InvocationId = Uuid::from_u128(2).into();
        let key = StreamInvocationId {
            callee_environment_id: EnvironmentId::new(),
            callee: AgentId::from_parts(7, 1),
            callee_fingerprint: AgentFingerprint(Uuid::from_u128(3)),
            idempotency_key: session,
        };
        let mut cache = RawSessionCache::default();
        cache.insert(
            key.clone(),
            Some(DurableStreamSessionStatus {
                session_key: Some(session),
                ..Default::default()
            }),
        );
        let returned = |invocation_id| OplogEntry::AgentInvocationReturned {
            timestamp: Timestamp::from(1),
            invocation_id,
            result: OplogPayload::Inline(Box::new(golem_common::model::oplog::ReturnedValue {
                value: Vec::new(),
                stream_bindings: Vec::new(),
            })),
            method_name: Some("produce".into()),
            component_revision: ComponentRevision::INITIAL,
        };
        cache.apply_entry(OplogIndex::from_u64(43), &returned(other));
        cache.apply_entry(OplogIndex::from_u64(44), &returned(session));
        cache.apply_entry(OplogIndex::from_u64(45), &returned(session));

        let status = cache
            .cached(&key.callee, &key)
            .unwrap()
            .flatten()
            .expect("the session status stays cached");
        assert_eq!(status.invocation_result, Some(OplogIndex::from_u64(44)));
    }
}
