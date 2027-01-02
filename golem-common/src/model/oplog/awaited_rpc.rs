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

use crate::model::durable_stream::StreamInvocationId;
use crate::model::{
    AgentFingerprint, AgentInvocationOutput, InvocationId, InvocationRequestKey, OplogIndex,
    OwnedAgentId, ShardEpoch, StoredAgentInvocationPayload,
};
use desert_rust::BinaryCodec;
use im::OrdMap;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The durable call that owns an awaited dispatch, including calls made by a tool body.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcSource {
    pub owner: OwnedAgentId,
    pub fingerprint: AgentFingerprint,
    pub start_index: OplogIndex,
}

/// Immutable, authorized preparation of an exact target. It contains no credentials.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct AwaitedRpcBinding {
    pub source: AwaitedRpcSource,
    pub target: OwnedAgentId,
    pub target_fingerprint: AgentFingerprint,
    pub request_key: InvocationRequestKey,
    pub method_name: String,
    pub payload: StoredAgentInvocationPayload,
    pub source_request_digest: [u8; 32],
    pub logical_streaming_origin: Option<StreamInvocationId>,
}

impl AwaitedRpcBinding {
    pub fn request_digest(request: &super::HostRequest) -> Result<[u8; 32], String> {
        let bytes = crate::serialization::serialize(request)?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }

    /// Identifies the whole binding, input included, where the binding itself is not kept.
    pub fn digest(&self) -> Result<[u8; 32], String> {
        let bytes = crate::serialization::serialize(self)?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }

    pub fn invocation_id(&self) -> InvocationId {
        self.request_key
            .finalize(
                self.target.agent_id,
                self.target_fingerprint,
                &self.method_name,
            )
            .id()
    }
}

/// An [`AwaitedRpcBinding`] without its payload. A dispatch sends the payload once, as the input of
/// its invocation, so its proof carries only this.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct AwaitedRpcCall {
    pub source: AwaitedRpcSource,
    pub target: OwnedAgentId,
    pub target_fingerprint: AgentFingerprint,
    pub request_key: InvocationRequestKey,
    pub method_name: String,
    pub source_request_digest: [u8; 32],
    pub logical_streaming_origin: Option<StreamInvocationId>,
}

impl AwaitedRpcCall {
    pub fn with_payload(self, payload: StoredAgentInvocationPayload) -> AwaitedRpcBinding {
        AwaitedRpcBinding {
            source: self.source,
            target: self.target,
            target_fingerprint: self.target_fingerprint,
            request_key: self.request_key,
            method_name: self.method_name,
            payload,
            source_request_digest: self.source_request_digest,
            logical_streaming_origin: self.logical_streaming_origin,
        }
    }
}

impl AwaitedRpcBinding {
    pub fn into_call(self) -> (AwaitedRpcCall, StoredAgentInvocationPayload) {
        (
            AwaitedRpcCall {
                source: self.source,
                target: self.target,
                target_fingerprint: self.target_fingerprint,
                request_key: self.request_key,
                method_name: self.method_name,
                source_request_digest: self.source_request_digest,
                logical_streaming_origin: self.logical_streaming_origin,
            },
            self.payload,
        )
    }
}

/// The binding the source committed before it sent the call. The target trusts the source shard
/// owner of `source_epoch` for it, and reads none of the source's history.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct AwaitedRpcProof {
    pub binding: Box<AwaitedRpcBinding>,
    pub binding_index: OplogIndex,
    pub source_epoch: ShardEpoch,
}

/// The wire form of a reservation relay, which carries the payload.
impl From<AwaitedRpcProof> for golem_api_grpc::proto::golem::worker::AwaitedRpcProof {
    fn from(proof: AwaitedRpcProof) -> Self {
        let (call, payload) = proof.binding.into_call();
        Self {
            call: serialize_proof_part(&call),
            payload: serialize_proof_part(&payload),
            binding_index: proof.binding_index.as_u64(),
            source_epoch: proof.source_epoch.0,
        }
    }
}

/// Decodes the wire form of a reservation relay. A dispatch proof has no payload, so it fails.
impl TryFrom<golem_api_grpc::proto::golem::worker::AwaitedRpcProof> for AwaitedRpcProof {
    type Error = String;

    fn try_from(
        proof: golem_api_grpc::proto::golem::worker::AwaitedRpcProof,
    ) -> Result<Self, String> {
        if proof.payload.is_empty() {
            return Err("awaited RPC proof has no payload".into());
        }
        let payload = crate::serialization::deserialize(&proof.payload)
            .map_err(|error| format!("awaited RPC proof has an invalid payload: {error}"))?;
        Self::decode(proof, payload)
    }
}

impl AwaitedRpcProof {
    /// The wire form of a dispatch, whose invocation input carries the payload.
    pub fn into_dispatch_wire(self) -> golem_api_grpc::proto::golem::worker::AwaitedRpcProof {
        let (call, _) = self.binding.into_call();
        golem_api_grpc::proto::golem::worker::AwaitedRpcProof {
            call: serialize_proof_part(&call),
            payload: Vec::new(),
            binding_index: self.binding_index.as_u64(),
            source_epoch: self.source_epoch.0,
        }
    }

    /// Decodes the proof of a dispatch with the payload of the invocation that carries it.
    pub fn try_from_dispatch_wire(
        proof: golem_api_grpc::proto::golem::worker::AwaitedRpcProof,
        payload: StoredAgentInvocationPayload,
    ) -> Result<Self, String> {
        if !proof.payload.is_empty() {
            return Err("awaited RPC dispatch proof repeats its payload".into());
        }
        Self::decode(proof, payload)
    }

    fn decode(
        proof: golem_api_grpc::proto::golem::worker::AwaitedRpcProof,
        payload: StoredAgentInvocationPayload,
    ) -> Result<Self, String> {
        if proof.call.is_empty() {
            return Err("awaited RPC proof has no call".into());
        }
        let call: AwaitedRpcCall = crate::serialization::deserialize(&proof.call)
            .map_err(|error| format!("awaited RPC proof has an invalid call: {error}"))?;
        let start_index = call.source.start_index.as_u64();
        if start_index == 0 || proof.binding_index <= start_index {
            return Err("awaited RPC proof has invalid source indexes".into());
        }
        Ok(Self {
            binding: Box::new(call.with_payload(payload)),
            binding_index: OplogIndex::from_u64(proof.binding_index),
            source_epoch: ShardEpoch(proof.source_epoch),
        })
    }
}

fn serialize_proof_part<T: desert_rust::BinarySerializer>(part: &T) -> Vec<u8> {
    crate::serialization::serialize(part).expect("an awaited RPC proof serializes")
}

fn decode_binding(bytes: &[u8], what: &str) -> Result<Box<AwaitedRpcBinding>, String> {
    if bytes.is_empty() {
        return Err(format!("{what} has no binding"));
    }
    crate::serialization::deserialize(bytes)
        .map(Box::new)
        .map_err(|error| format!("{what} has an invalid binding: {error}"))
}

/// The cancellation of a bound call that the source committed at `cancelled_index`, with the
/// binding the target reserved for. Like [`AwaitedRpcProof`], it is trusted for the source shard
/// owner of `source_epoch`.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct DroppedRpcCancelProof {
    pub binding: Box<AwaitedRpcBinding>,
    pub cancelled_index: OplogIndex,
    pub source_epoch: ShardEpoch,
}

impl From<DroppedRpcCancelProof> for golem_api_grpc::proto::golem::worker::DroppedRpcCancelProof {
    fn from(proof: DroppedRpcCancelProof) -> Self {
        Self {
            binding: serialize_proof_part(proof.binding.as_ref()),
            cancelled_index: proof.cancelled_index.as_u64(),
            source_epoch: proof.source_epoch.0,
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::DroppedRpcCancelProof>
    for DroppedRpcCancelProof
{
    type Error = String;

    fn try_from(
        proof: golem_api_grpc::proto::golem::worker::DroppedRpcCancelProof,
    ) -> Result<Self, String> {
        let binding = decode_binding(&proof.binding, "dropped RPC proof")?;
        let start_index = binding.source.start_index.as_u64();
        if start_index == 0 || proof.cancelled_index <= start_index {
            return Err("dropped RPC proof has invalid source indexes".into());
        }
        Ok(Self {
            binding,
            cancelled_index: OplogIndex::from_u64(proof.cancelled_index),
            source_epoch: ShardEpoch(proof.source_epoch),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum DroppedRpcCancelDisposition {
    Fenced,
    Withdrawn,
    Requested,
    Finished,
    ObserverDetached,
    /// The bound target incarnation no longer exists, so no dispatch can reach it.
    TargetGone,
}

impl From<DroppedRpcCancelDisposition>
    for golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition
{
    fn from(disposition: DroppedRpcCancelDisposition) -> Self {
        match disposition {
            DroppedRpcCancelDisposition::Fenced => Self::Fenced,
            DroppedRpcCancelDisposition::Withdrawn => Self::Withdrawn,
            DroppedRpcCancelDisposition::Requested => Self::Requested,
            DroppedRpcCancelDisposition::Finished => Self::Finished,
            DroppedRpcCancelDisposition::ObserverDetached => Self::ObserverDetached,
            DroppedRpcCancelDisposition::TargetGone => Self::TargetGone,
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition>
    for DroppedRpcCancelDisposition
{
    type Error = String;

    fn try_from(
        disposition: golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition,
    ) -> Result<Self, String> {
        use golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition as Wire;
        match disposition {
            Wire::Fenced => Ok(Self::Fenced),
            Wire::Withdrawn => Ok(Self::Withdrawn),
            Wire::Requested => Ok(Self::Requested),
            Wire::Finished => Ok(Self::Finished),
            Wire::ObserverDetached => Ok(Self::ObserverDetached),
            Wire::TargetGone => Ok(Self::TargetGone),
            Wire::Unspecified => Err("dropped RPC disposition is unspecified".into()),
        }
    }
}

/// Protocol facts are hints: the source and target actors fold them without guest execution.
/// A reservation protects its identity but grants no permission to execute an invocation.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub enum AwaitedRpcRecord {
    Reserved {
        binding: Box<AwaitedRpcBinding>,
        fenced: bool,
    },
    Bound {
        binding: Box<AwaitedRpcBinding>,
    },
    Disposition {
        invocation_id: InvocationId,
        reservation_index: OplogIndex,
        disposition: DroppedRpcCancelDisposition,
    },
    Observed {
        invocation_id: InvocationId,
        reservation_index: OplogIndex,
        output: Box<AgentInvocationOutput>,
    },
    Acknowledged {
        invocation_id: InvocationId,
        cancelled_index: OplogIndex,
        binding_index: OplogIndex,
        disposition: DroppedRpcCancelDisposition,
    },
    /// An index-preserving fork hint with no dispatch or cancellation authority.
    Forked {
        invocation_id: InvocationId,
    },
    /// Written with a `Revert` of the target for a reservation that must outlive it. The source
    /// does not cancel an acknowledged call again, so the revert keeps the answer to a dropped
    /// call. It keeps an undropped reservation (no disposition) while its invocation stays
    /// pending, so that the source can still cancel that invocation or dispatch it again.
    /// It does not refer to the `Reserved` entry, which the revert can remove too.
    CarriedReservation {
        invocation_id: InvocationId,
        binding_digest: [u8; 32],
        disposition: Option<DroppedRpcCancelDisposition>,
    },
}

/// Durable target protection. Neither a restart nor a repeated preparation reopens it.
/// The input and the output stay in the oplog entries that it refers to.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcReservation {
    /// The `Reserved` entry, or the `CarriedReservation` entry when a revert removed it.
    pub index: OplogIndex,
    pub binding_digest: [u8; 32],
    pub disposition: Option<DroppedRpcCancelDisposition>,
    /// The `Observed` entry, which holds the output.
    pub observation: Option<OplogIndex>,
}

/// The committed binding of a source call. The binding itself is in
/// [`AwaitedRpcState::binding_records`].
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcBindingRef {
    /// The `Bound` entry.
    pub index: OplogIndex,
    pub digest: [u8; 32],
    pub invocation_id: InvocationId,
}

/// The target's answer to the cancellation of a bound source call, as the source recorded it.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcAcknowledgement {
    /// The `Cancelled` entry.
    pub cancelled_index: OplogIndex,
    /// The `Bound` entry.
    pub binding_index: OplogIndex,
    pub disposition: DroppedRpcCancelDisposition,
}

/// The awaited RPC part of the agent status. It holds no outputs: an observation stays in its
/// `Observed` entry. The input of an open source call is in `binding_records`, which the status
/// cache keeps outside its core, one field for each call.
#[derive(Clone, Debug, Default, PartialEq, BinaryCodec)]
pub struct AwaitedRpcState {
    /// The reservations this target made. They protect against delayed dispatches, so only a
    /// revert removes them. It carries forward the answers to dropped calls and the reservations
    /// of invocations that stay pending. The status cache keeps each one in a field of its own.
    pub reservations: OrdMap<InvocationId, AwaitedRpcReservation>,
    /// The bound source calls, by `Start` index, that have no terminal or whose cancellation is
    /// not acknowledged.
    pub bindings: BTreeMap<OplogIndex, AwaitedRpcBindingRef>,
    /// The binding of each entry of `bindings`, by the same `Start` index. A map node has room for
    /// all its values inline, so the map holds the large bindings by reference.
    pub binding_records: OrdMap<OplogIndex, Arc<AwaitedRpcBinding>>,
    /// Intent-bearing Cancelled index to its immutable binding index.
    pub pending_cancellations: BTreeMap<OplogIndex, OplogIndex>,
    /// The acknowledged cancellations of bound source calls, by `Start` index. Such a call has
    /// left `bindings`, and this keeps it from getting another terminal or a different answer.
    /// The status cache keeps each one in a field of its own.
    pub acknowledgements: OrdMap<OplogIndex, AwaitedRpcAcknowledgement>,
}

impl AwaitedRpcState {
    /// The binding of the open source call that started at `start_index`.
    pub fn binding(&self, start_index: OplogIndex) -> Option<&AwaitedRpcBinding> {
        self.binding_records.get(&start_index).map(Arc::as_ref)
    }

    fn remove_binding(&mut self, start_index: &OplogIndex) {
        self.bindings.remove(start_index);
        self.binding_records.remove(start_index);
    }

    /// The `Start` index and the reference of the binding committed at `binding_index`.
    pub fn binding_at(
        &self,
        binding_index: OplogIndex,
    ) -> Option<(OplogIndex, &AwaitedRpcBindingRef)> {
        self.bindings
            .iter()
            .find(|(_, binding)| binding.index == binding_index)
            .map(|(start_index, binding)| (*start_index, binding))
    }

    pub fn apply_entry(
        &mut self,
        index: OplogIndex,
        entry: &super::OplogEntry,
    ) -> Result<(), String> {
        match entry {
            super::OplogEntry::AwaitedRpc { record, .. } => {
                let super::OplogPayload::Inline(record) = record else {
                    return Err(format!("awaited RPC payload at {index} was not hydrated"));
                };
                self.apply(index, record)
            }
            super::OplogEntry::End { start_index, .. }
            | super::OplogEntry::Cancelled { start_index, .. } => {
                let bound_at = self.bindings.get(start_index).map(|binding| binding.index);
                if self.acknowledgements.contains_key(start_index)
                    || bound_at.is_some_and(|bound_at| {
                        self.pending_cancellations
                            .values()
                            .any(|cancelled| *cancelled == bound_at)
                    })
                {
                    return Err(format!("duplicate bound call terminal at {index}"));
                }
                if let super::OplogEntry::Cancelled {
                    awaited_rpc_binding: Some(binding_index),
                    ..
                } = entry
                {
                    if bound_at != Some(*binding_index) {
                        return Err(format!(
                            "awaited RPC cancellation at {index} has no matching binding"
                        ));
                    }
                    // The relay still needs the binding, until the target's answer is recorded.
                    self.pending_cancellations.insert(index, *binding_index);
                } else {
                    self.remove_binding(start_index);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Fold only retained, non-reverted entries. Conflicting protocol facts fail recovery closed.
    pub fn apply(&mut self, index: OplogIndex, record: &AwaitedRpcRecord) -> Result<(), String> {
        match record {
            AwaitedRpcRecord::Reserved { binding, fenced } => {
                let id = binding.invocation_id();
                if self.reservations.contains_key(&id) {
                    return Err(format!("duplicate awaited RPC reservation at {index}"));
                }
                self.reservations.insert(
                    id,
                    AwaitedRpcReservation {
                        index,
                        binding_digest: binding.digest()?,
                        disposition: fenced.then_some(DroppedRpcCancelDisposition::Fenced),
                        observation: None,
                    },
                );
            }
            AwaitedRpcRecord::Bound { binding } => {
                if self.bindings.contains_key(&binding.source.start_index)
                    || self
                        .acknowledgements
                        .contains_key(&binding.source.start_index)
                {
                    return Err(format!("duplicate awaited RPC binding at {index}"));
                }
                self.bindings.insert(
                    binding.source.start_index,
                    AwaitedRpcBindingRef {
                        index,
                        digest: binding.digest()?,
                        invocation_id: binding.invocation_id(),
                    },
                );
                self.binding_records.insert(
                    binding.source.start_index,
                    Arc::new(binding.as_ref().clone()),
                );
            }
            AwaitedRpcRecord::Disposition {
                invocation_id,
                reservation_index,
                disposition,
            } => {
                let reservation = self
                    .reservations
                    .get_mut(invocation_id)
                    .filter(|reservation| reservation.index == *reservation_index)
                    .ok_or_else(|| {
                        format!("awaited RPC disposition at {index} has no reservation")
                    })?;
                if reservation
                    .disposition
                    .is_some_and(|existing| existing != *disposition)
                {
                    return Err(format!("conflicting awaited RPC disposition at {index}"));
                }
                reservation.disposition = Some(*disposition);
            }
            AwaitedRpcRecord::Observed {
                invocation_id,
                reservation_index,
                ..
            } => {
                let reservation = self
                    .reservations
                    .get_mut(invocation_id)
                    .filter(|reservation| reservation.index == *reservation_index)
                    .ok_or_else(|| {
                        format!("awaited RPC observation at {index} has no reservation")
                    })?;
                if reservation.disposition.is_some() || reservation.observation.is_some() {
                    return Err(format!(
                        "awaited RPC observation at {index} follows acceptance or cancellation"
                    ));
                }
                reservation.observation = Some(index);
            }
            AwaitedRpcRecord::Acknowledged {
                invocation_id,
                cancelled_index,
                binding_index,
                disposition,
            } => {
                let start_index = self
                    .binding_at(*binding_index)
                    .filter(|(_, binding)| {
                        binding.invocation_id == *invocation_id
                            && self.pending_cancellations.get(cancelled_index)
                                == Some(binding_index)
                    })
                    .map(|(start_index, _)| start_index)
                    .ok_or_else(|| {
                        format!("awaited RPC acknowledgement at {index} has no intent")
                    })?;
                self.pending_cancellations.remove(cancelled_index);
                self.remove_binding(&start_index);
                self.acknowledgements.insert(
                    start_index,
                    AwaitedRpcAcknowledgement {
                        cancelled_index: *cancelled_index,
                        binding_index: *binding_index,
                        disposition: *disposition,
                    },
                );
            }
            AwaitedRpcRecord::Forked { .. } => {}
            AwaitedRpcRecord::CarriedReservation {
                invocation_id,
                binding_digest,
                disposition,
            } => match self.reservations.get_mut(invocation_id) {
                Some(reservation) => {
                    if reservation.binding_digest != *binding_digest
                        || reservation
                            .disposition
                            .is_some_and(|existing| Some(existing) != *disposition)
                    {
                        return Err(format!(
                            "conflicting carried awaited RPC reservation at {index}"
                        ));
                    }
                    reservation.disposition = *disposition;
                }
                None => {
                    self.reservations.insert(
                        *invocation_id,
                        AwaitedRpcReservation {
                            index,
                            binding_digest: *binding_digest,
                            disposition: *disposition,
                            observation: None,
                        },
                    );
                }
            },
        }
        Ok(())
    }
}

impl AwaitedRpcRecord {
    pub fn invocation_id(&self) -> InvocationId {
        match self {
            Self::Reserved { binding, .. } | Self::Bound { binding } => binding.invocation_id(),
            Self::Disposition { invocation_id, .. }
            | Self::Observed { invocation_id, .. }
            | Self::Acknowledged { invocation_id, .. }
            | Self::Forked { invocation_id }
            | Self::CarriedReservation { invocation_id, .. } => *invocation_id,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Reserved { .. } => "reserved",
            Self::Bound { .. } => "bound",
            Self::Disposition { .. } => "disposition",
            Self::Observed { .. } => "observed",
            Self::Acknowledged { .. } => "acknowledged",
            Self::Forked { .. } => "forked",
            Self::CarriedReservation { .. } => "carried-reservation",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AgentId;
    use crate::model::environment::EnvironmentId;
    use prost::Message;
    use test_r::test;

    fn binding(start_index: u64) -> Box<AwaitedRpcBinding> {
        let environment_id = EnvironmentId::new();
        Box::new(AwaitedRpcBinding {
            source: AwaitedRpcSource {
                owner: OwnedAgentId::new(environment_id, &AgentId::from_parts(72, 13)),
                fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
                start_index: OplogIndex::from_u64(start_index),
            },
            target: OwnedAgentId::new(environment_id, &AgentId::from_parts(73, 17)),
            target_fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
            request_key: InvocationRequestKey::Internal(crate::model::IdempotencyKey::new(
                "awaited-rpc-proof".to_string(),
            )),
            method_name: "run".to_string(),
            payload: StoredAgentInvocationPayload::SaveSnapshot {
                caller: crate::base_model::caller::Caller::anonymous(),
            },
            source_request_digest: [7; 32],
            logical_streaming_origin: None,
        })
    }

    #[test]
    fn awaited_rpc_proof_wire_roundtrip_preserves_the_binding_and_zero_epoch() {
        use golem_api_grpc::proto::golem::worker::AwaitedRpcProof as Wire;
        let proof = AwaitedRpcProof {
            binding: binding(19),
            binding_index: OplogIndex::from_u64(23),
            source_epoch: ShardEpoch(0),
        };
        let wire: Wire = proof.clone().into();
        let decoded = Wire::decode(wire.encode_to_vec().as_slice()).unwrap();
        assert_eq!(AwaitedRpcProof::try_from(decoded).unwrap(), proof);

        let mut missing_call = wire.clone();
        missing_call.call.clear();
        let mut truncated_call = wire.clone();
        truncated_call.call.truncate(wire.call.len() / 2);
        let mut missing_payload = wire.clone();
        missing_payload.payload.clear();
        let mut same_index = wire.clone();
        same_index.binding_index = 19;
        let mut reversed_indexes = wire.clone();
        reversed_indexes.binding_index = 18;
        let mut zero_start = wire;
        zero_start.call = serialize_proof_part(&binding(0).into_call().0);
        zero_start.binding_index = 1;
        for malformed in [
            missing_call,
            truncated_call,
            missing_payload,
            same_index,
            reversed_indexes,
            zero_start,
        ] {
            assert!(AwaitedRpcProof::try_from(malformed).is_err());
        }
    }

    #[test]
    fn a_dispatch_proof_leaves_the_payload_to_its_invocation() {
        let mut large = binding(19);
        large.payload = StoredAgentInvocationPayload::AgentInitialization {
            input: crate::schema::schema_value::SchemaValue::String("x".repeat(1024 * 1024)),
            caller: crate::base_model::caller::Caller::anonymous(),
            parent_invocation: None,
        };
        let proof = AwaitedRpcProof {
            binding: large.clone(),
            binding_index: OplogIndex::from_u64(23),
            source_epoch: ShardEpoch(4),
        };
        let wire = proof.clone().into_dispatch_wire();
        assert!(wire.payload.is_empty());
        assert!(
            wire.encode_to_vec().len() < 1024,
            "the input travels only once"
        );
        assert_eq!(
            AwaitedRpcProof::try_from_dispatch_wire(wire.clone(), large.payload.clone()).unwrap(),
            proof
        );
        assert!(
            AwaitedRpcProof::try_from(wire).is_err(),
            "a relay needs the payload"
        );
        let relay: golem_api_grpc::proto::golem::worker::AwaitedRpcProof = proof.into();
        assert!(
            AwaitedRpcProof::try_from_dispatch_wire(relay, large.payload).is_err(),
            "a dispatch must not carry the input twice"
        );
    }

    #[test]
    fn dropped_rpc_proof_wire_roundtrip_keeps_the_terminal_distinct_from_the_start() {
        use golem_api_grpc::proto::golem::worker::DroppedRpcCancelProof as Wire;
        let proof = DroppedRpcCancelProof {
            binding: binding(19),
            cancelled_index: OplogIndex::from_u64(29),
            source_epoch: ShardEpoch(0),
        };
        let wire: Wire = proof.clone().into();
        assert_eq!(
            DroppedRpcCancelProof::try_from(Wire::decode(wire.encode_to_vec().as_slice()).unwrap())
                .unwrap(),
            proof
        );
        let mut missing_binding = wire.clone();
        missing_binding.binding.clear();
        assert!(DroppedRpcCancelProof::try_from(missing_binding).is_err());
        let mut at_start = wire;
        at_start.cancelled_index = 19;
        assert!(DroppedRpcCancelProof::try_from(at_start).is_err());
        for disposition in [
            DroppedRpcCancelDisposition::Fenced,
            DroppedRpcCancelDisposition::Withdrawn,
            DroppedRpcCancelDisposition::Requested,
            DroppedRpcCancelDisposition::Finished,
            DroppedRpcCancelDisposition::ObserverDetached,
        ] {
            let wire = golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition::from(
                disposition,
            );
            assert_eq!(
                DroppedRpcCancelDisposition::try_from(wire).unwrap(),
                disposition
            );
        }
        assert!(
            DroppedRpcCancelDisposition::try_from(
                golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition::Unspecified
            )
            .is_err()
        );
    }
}
