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

    /// Identifies the call, input included, where the binding itself is not kept. It leaves out
    /// the call's `Start` index: when the source is reverted into a tool body, the body makes the
    /// same call again, with the same request key, under a new `Start`.
    pub fn digest(&self) -> Result<[u8; 32], String> {
        let mut call = self.clone();
        call.source.start_index = OplogIndex::NONE;
        let bytes = crate::serialization::serialize(&call)?;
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

/// A pointer to committed evidence, not a credential or a claim about target authority.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcProof {
    pub source: AwaitedRpcSource,
    pub binding_index: OplogIndex,
    pub source_epoch: ShardEpoch,
}

impl From<AwaitedRpcProof> for golem_api_grpc::proto::golem::worker::AwaitedRpcProof {
    fn from(proof: AwaitedRpcProof) -> Self {
        Self {
            source_environment_id: Some(proof.source.owner.environment_id.into()),
            source_agent_id: Some(proof.source.owner.agent_id.into()),
            source_fingerprint: Some(proof.source.fingerprint.0.into()),
            start_index: proof.source.start_index.as_u64(),
            binding_index: proof.binding_index.as_u64(),
            source_epoch: proof.source_epoch.0,
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::AwaitedRpcProof> for AwaitedRpcProof {
    type Error = String;

    fn try_from(
        proof: golem_api_grpc::proto::golem::worker::AwaitedRpcProof,
    ) -> Result<Self, String> {
        if proof.start_index == 0 || proof.binding_index <= proof.start_index {
            return Err("awaited RPC proof has invalid source indexes".into());
        }
        let environment_id = proof
            .source_environment_id
            .ok_or("awaited RPC proof has no source environment")?
            .try_into()?;
        let agent_id = proof
            .source_agent_id
            .ok_or("awaited RPC proof has no source agent")?
            .try_into()?;
        Ok(Self {
            source: AwaitedRpcSource {
                owner: OwnedAgentId::new(environment_id, &agent_id),
                fingerprint: AgentFingerprint(
                    proof
                        .source_fingerprint
                        .ok_or("awaited RPC proof has no source fingerprint")?
                        .into(),
                ),
                start_index: OplogIndex::from_u64(proof.start_index),
            },
            binding_index: OplogIndex::from_u64(proof.binding_index),
            source_epoch: ShardEpoch(proof.source_epoch),
        })
    }
}

/// A relay derives its target and starter from these source records, never from wire assertions.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct DroppedRpcCancelProof {
    pub source: AwaitedRpcSource,
    pub cancelled_index: OplogIndex,
    pub source_epoch: ShardEpoch,
}

impl From<DroppedRpcCancelProof> for golem_api_grpc::proto::golem::worker::DroppedRpcCancelProof {
    fn from(proof: DroppedRpcCancelProof) -> Self {
        Self {
            source_environment_id: Some(proof.source.owner.environment_id.into()),
            source_agent_id: Some(proof.source.owner.agent_id.into()),
            source_fingerprint: Some(proof.source.fingerprint.0.into()),
            start_index: proof.source.start_index.as_u64(),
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
        if proof.start_index == 0 || proof.cancelled_index <= proof.start_index {
            return Err("dropped RPC proof has invalid source indexes".into());
        }
        let environment_id = proof
            .source_environment_id
            .ok_or("dropped RPC proof has no source environment")?
            .try_into()?;
        let agent_id = proof
            .source_agent_id
            .ok_or("dropped RPC proof has no source agent")?
            .try_into()?;
        Ok(Self {
            source: AwaitedRpcSource {
                owner: OwnedAgentId::new(environment_id, &agent_id),
                fingerprint: AgentFingerprint(
                    proof
                        .source_fingerprint
                        .ok_or("dropped RPC proof has no source fingerprint")?
                        .into(),
                ),
                start_index: OplogIndex::from_u64(proof.start_index),
            },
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
    /// Written with a `Revert` of the target that removes the answer to a dropped call. The
    /// source does not cancel an acknowledged call again, so the answer must outlive the revert.
    /// It does not refer to the `Reserved` entry, which the revert can remove too.
    CarriedDisposition {
        invocation_id: InvocationId,
        binding_digest: [u8; 32],
        disposition: DroppedRpcCancelDisposition,
    },
}

/// Durable target protection. Neither a restart nor a repeated preparation reopens it.
/// The input and the output stay in the oplog entries that it refers to.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcReservation {
    /// The `Reserved` entry, or the `CarriedDisposition` entry when a revert removed it.
    pub index: OplogIndex,
    pub binding_digest: [u8; 32],
    pub disposition: Option<DroppedRpcCancelDisposition>,
    /// The `Observed` entry, which holds the output.
    pub observation: Option<OplogIndex>,
}

/// The committed binding of a source call. The binding itself stays in its `Bound` entry.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcBindingRef {
    /// The `Bound` entry.
    pub index: OplogIndex,
    pub digest: [u8; 32],
    pub invocation_id: InvocationId,
}

/// The awaited RPC part of the agent status. It holds references, never inputs or outputs. It
/// forgets finished source calls, so only [`AwaitedRpcHistory`] detects a second terminal or a
/// binding that follows its call's terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq, BinaryCodec)]
pub struct AwaitedRpcState {
    /// The reservations this target made. They protect against delayed dispatches, so only a
    /// revert removes them, and it carries the answers to dropped calls forward. The status cache
    /// keeps each one in a field of its own.
    pub reservations: OrdMap<InvocationId, AwaitedRpcReservation>,
    /// The bound source calls, by `Start` index, that have no terminal or whose cancellation is
    /// not acknowledged.
    pub bindings: BTreeMap<OplogIndex, AwaitedRpcBindingRef>,
    /// Intent-bearing Cancelled index to its immutable binding index.
    pub pending_cancellations: BTreeMap<OplogIndex, OplogIndex>,
}

/// The state together with the facts about finished source calls. It grows with the history, so
/// it is folded on demand and never becomes part of the agent status.
#[derive(Clone, Debug, Default)]
pub struct AwaitedRpcHistory {
    pub state: AwaitedRpcState,
    /// The terminal index of each bound source call, independently of guest replay skips.
    pub source_terminals: BTreeMap<OplogIndex, OplogIndex>,
    pub acknowledgements: BTreeMap<OplogIndex, (OplogIndex, DroppedRpcCancelDisposition)>,
}

impl AwaitedRpcHistory {
    pub fn apply_entry(
        &mut self,
        index: OplogIndex,
        entry: &super::OplogEntry,
    ) -> Result<(), String> {
        match entry {
            super::OplogEntry::End { start_index, .. }
            | super::OplogEntry::Cancelled { start_index, .. } => {
                if self.source_terminals.contains_key(start_index) {
                    return Err(format!("duplicate bound call terminal at {index}"));
                }
                if self.state.bindings.contains_key(start_index) {
                    self.source_terminals.insert(*start_index, index);
                }
            }
            super::OplogEntry::AwaitedRpc {
                record: super::OplogPayload::Inline(record),
                ..
            } => match record.as_ref() {
                AwaitedRpcRecord::Bound { binding }
                    if self
                        .source_terminals
                        .contains_key(&binding.source.start_index) =>
                {
                    return Err(format!(
                        "awaited RPC binding at {index} follows its call's terminal"
                    ));
                }
                AwaitedRpcRecord::Acknowledged {
                    cancelled_index,
                    binding_index,
                    disposition,
                    ..
                } => {
                    self.acknowledgements
                        .insert(*cancelled_index, (*binding_index, *disposition));
                }
                _ => {}
            },
            _ => {}
        }
        self.state.apply_entry(index, entry)
    }
}

impl AwaitedRpcState {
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
                if bound_at.is_some_and(|bound_at| {
                    self.pending_cancellations
                        .values()
                        .any(|cancelled| *cancelled == bound_at)
                }) {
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
                    self.bindings.remove(start_index);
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
                if self.bindings.contains_key(&binding.source.start_index) {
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
                ..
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
                self.bindings.remove(&start_index);
            }
            AwaitedRpcRecord::Forked { .. } => {}
            AwaitedRpcRecord::CarriedDisposition {
                invocation_id,
                binding_digest,
                disposition,
            } => match self.reservations.get_mut(invocation_id) {
                Some(reservation) => {
                    if reservation.binding_digest != *binding_digest
                        || reservation
                            .disposition
                            .is_some_and(|existing| existing != *disposition)
                    {
                        return Err(format!(
                            "conflicting carried awaited RPC disposition at {index}"
                        ));
                    }
                    reservation.disposition = Some(*disposition);
                }
                None => {
                    self.reservations.insert(
                        *invocation_id,
                        AwaitedRpcReservation {
                            index,
                            binding_digest: *binding_digest,
                            disposition: Some(*disposition),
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
            | Self::CarriedDisposition { invocation_id, .. } => *invocation_id,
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
            Self::CarriedDisposition { .. } => "carried-disposition",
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

    #[test]
    fn awaited_rpc_proof_wire_roundtrip_preserves_zero_epoch_and_identity() {
        let proof = AwaitedRpcProof {
            source: AwaitedRpcSource {
                owner: OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(72, 13)),
                fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
                start_index: OplogIndex::from_u64(19),
            },
            binding_index: OplogIndex::from_u64(23),
            source_epoch: ShardEpoch(0),
        };
        let wire: golem_api_grpc::proto::golem::worker::AwaitedRpcProof = proof.clone().into();
        let decoded = golem_api_grpc::proto::golem::worker::AwaitedRpcProof::decode(
            wire.encode_to_vec().as_slice(),
        )
        .unwrap();
        assert_eq!(AwaitedRpcProof::try_from(decoded).unwrap(), proof);

        let mut missing_environment = wire;
        missing_environment.source_environment_id = None;
        let mut missing_agent = wire;
        missing_agent.source_agent_id = None;
        let mut missing_fingerprint = wire;
        missing_fingerprint.source_fingerprint = None;
        let mut missing_start = wire;
        missing_start.start_index = 0;
        let mut same_index = wire;
        same_index.binding_index = wire.start_index;
        let mut reversed_indexes = wire;
        reversed_indexes.binding_index = wire.start_index - 1;
        for malformed in [
            missing_environment,
            missing_agent,
            missing_fingerprint,
            missing_start,
            same_index,
            reversed_indexes,
        ] {
            assert!(AwaitedRpcProof::try_from(malformed).is_err());
        }
    }

    #[test]
    fn dropped_rpc_proof_wire_roundtrip_keeps_the_terminal_distinct_from_a_binding() {
        use golem_api_grpc::proto::golem::worker::DroppedRpcCancelProof as Wire;
        let proof = DroppedRpcCancelProof {
            source: AwaitedRpcSource {
                owner: OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(73, 17)),
                fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
                start_index: OplogIndex::from_u64(19),
            },
            cancelled_index: OplogIndex::from_u64(29),
            source_epoch: ShardEpoch(0),
        };
        let wire: Wire = proof.clone().into();
        assert_eq!(
            DroppedRpcCancelProof::try_from(Wire::decode(wire.encode_to_vec().as_slice()).unwrap())
                .unwrap(),
            proof
        );
        let mut missing_environment = wire;
        missing_environment.source_environment_id = None;
        assert!(DroppedRpcCancelProof::try_from(missing_environment).is_err());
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
