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

//! Sealed webhook and promise IDs.
//!
//! A sealed ID holds the owner of a webhook or a promise, its kind and the owner's number for it,
//! encrypted and authenticated with a key of the installation's key ring. Any service that has
//! the key ring opens the ID and finds the owner and its executor from the ID alone, and the text
//! of the ID shows nothing of the owner.
//!
//! The text is `webhook_` or `promise_`, then the fixed-width base62 of the envelope:
//!
//! - the version byte;
//! - the key ID byte, which names the key of the key ring that sealed the ID;
//! - a random 12-byte nonce;
//! - the AES-256-GCM-SIV (RFC 8452) ciphertext of the payload, with its 16-byte tag.
//!
//! The payload is the owner tag byte, the environment ID, the agent ID, the fingerprint or the
//! invocation ID, the kind tag byte and the big-endian number. The associated data is the prefix,
//! the version byte and the key ID byte.

use crate::base_model::environment::EnvironmentId;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId, base62};

const VERSION: u8 = 1;
const NONCE_LEN: usize = 12;
/// The version byte, the key ID byte and the nonce.
const HEADER_LEN: usize = 2 + NONCE_LEN;
/// The owner tag, three UUIDs, the kind tag and the number.
const PAYLOAD_LEN: usize = 1 + 3 * 16 + 1 + 8;
const TAG_LEN: usize = 16;
const ENVELOPE_LEN: usize = HEADER_LEN + PAYLOAD_LEN + TAG_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SealedIdKind {
    Webhook,
    Promise,
}

impl SealedIdKind {
    /// The prefix of the text of an ID of this kind.
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Webhook => "webhook_",
            Self::Promise => "promise_",
        }
    }
}

/// The owner of a webhook or a promise. The agent ID of either owner routes to the owner's
/// executor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SealedIdOwner {
    /// An agent, with the fingerprint of the incarnation that owns the webhook or promise. A
    /// re-created agent keeps its agent ID but gets a new fingerprint.
    Agent {
        environment_id: EnvironmentId,
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
    },
    /// A tool invocation, by the agent ID of its executor address and its invocation ID. Each
    /// invocation ID is unique, so a tool invocation needs no fingerprint.
    Tool {
        environment_id: EnvironmentId,
        agent_id: AgentId,
        invocation_id: InvocationId,
    },
}

impl SealedIdOwner {
    pub fn environment_id(&self) -> EnvironmentId {
        match self {
            Self::Agent { environment_id, .. } | Self::Tool { environment_id, .. } => {
                *environment_id
            }
        }
    }

    /// The agent ID that routes to the owner's executor.
    pub fn agent_id(&self) -> AgentId {
        match self {
            Self::Agent { agent_id, .. } | Self::Tool { agent_id, .. } => *agent_id,
        }
    }
}

/// A webhook or a promise, named by its owner, its kind and the owner's number for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SealedId {
    owner: SealedIdOwner,
    kind: SealedIdKind,
    number: u64,
}

impl SealedId {
    pub fn new(owner: SealedIdOwner, kind: SealedIdKind, number: u64) -> Self {
        Self {
            owner,
            kind,
            number,
        }
    }

    pub fn owner(&self) -> SealedIdOwner {
        self.owner
    }

    pub fn kind(&self) -> SealedIdKind {
        self.kind
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    /// Whether `text` has the form of a sealed ID of `kind`: its prefix, then base62 of an
    /// envelope of the right length and version. This needs no key, so it does not show that the
    /// installation sealed the text.
    pub fn is_well_formed(kind: SealedIdKind, text: &str) -> bool {
        envelope(kind, text).is_some()
    }
}

/// The envelope of a well-formed text of `kind`.
fn envelope(kind: SealedIdKind, text: &str) -> Option<Vec<u8>> {
    let envelope = base62::decode(text.strip_prefix(kind.prefix())?, ENVELOPE_LEN)?;
    (envelope[0] == VERSION).then_some(envelope)
}

#[cfg(feature = "full")]
pub use sealing::{NonIssuedAgentId, SealingKeyRing, SealingKeyRingError, UnknownSealedId};

#[cfg(feature = "full")]
mod sealing {
    use super::*;
    use aes_gcm_siv::aead::{Aead, KeyInit, Payload};
    use aes_gcm_siv::{Aes256GcmSiv, Nonce};
    use rand::TryRngCore;
    use rand::rngs::OsRng;
    use uuid::Uuid;

    const AGENT_OWNER: u8 = 0;
    const TOOL_OWNER: u8 = 1;
    const WEBHOOK: u8 = 0;
    const PROMISE: u8 = 1;

    /// A sealed ID that does not open: its text is malformed, no key of the ring sealed it, it was
    /// changed, or it has another kind. Callers answer it as an unknown ID.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
    #[error("unknown ID")]
    pub struct UnknownSealedId;

    /// An owner whose agent ID is not an issued agent ID. No ID of such an owner would open, so
    /// the key ring does not seal it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
    #[error("the owner's agent ID is not an issued agent ID")]
    pub struct NonIssuedAgentId;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
    pub enum SealingKeyRingError {
        #[error("the sealing key ring has no key")]
        Empty,
        #[error("the sealing key ring has key ID {0} more than once")]
        DuplicateKeyId(u8),
    }

    /// The installation's sealing keys. The newest key seals new IDs, and every key opens the
    /// IDs that it sealed, so adding a key rotates the ring without breaking outstanding IDs.
    pub struct SealingKeyRing {
        keys: Vec<(u8, Aes256GcmSiv)>,
    }

    impl SealingKeyRing {
        /// A key ring of `(key ID, key)` pairs, oldest first.
        pub fn new(
            keys: impl IntoIterator<Item = (u8, [u8; 32])>,
        ) -> Result<Self, SealingKeyRingError> {
            let mut ring = Vec::new();
            for (key_id, key) in keys {
                if ring.iter().any(|(id, _)| *id == key_id) {
                    return Err(SealingKeyRingError::DuplicateKeyId(key_id));
                }
                ring.push((key_id, Aes256GcmSiv::new(&key.into())));
            }
            if ring.is_empty() {
                Err(SealingKeyRingError::Empty)
            } else {
                Ok(Self { keys: ring })
            }
        }

        /// The text of `id`, sealed with the newest key and a random nonce.
        pub fn seal(&self, id: &SealedId) -> Result<String, NonIssuedAgentId> {
            if !id.owner.agent_id().is_issued() {
                return Err(NonIssuedAgentId);
            }
            let (key_id, cipher) = self.keys.last().expect("a sealing key ring has a key");
            let mut nonce = [0u8; NONCE_LEN];
            OsRng
                .try_fill_bytes(&mut nonce)
                .expect("Failed to generate random bytes");
            let ciphertext = cipher
                .encrypt(
                    &Nonce::from(nonce),
                    Payload {
                        msg: &payload(id),
                        aad: &associated_data(id.kind, VERSION, *key_id),
                    },
                )
                .expect("sealing a payload of a fixed size does not fail");
            let mut envelope = Vec::with_capacity(ENVELOPE_LEN);
            envelope.extend([VERSION, *key_id]);
            envelope.extend(nonce);
            envelope.extend(ciphertext);
            Ok(format!("{}{}", id.kind.prefix(), base62::encode(&envelope)))
        }

        /// The sealed ID of `kind` that `text` holds.
        pub fn open(&self, kind: SealedIdKind, text: &str) -> Result<SealedId, UnknownSealedId> {
            let envelope = envelope(kind, text).ok_or(UnknownSealedId)?;
            let key_id = envelope[1];
            let (_, cipher) = self
                .keys
                .iter()
                .find(|(id, _)| *id == key_id)
                .ok_or(UnknownSealedId)?;
            let payload = cipher
                .decrypt(
                    Nonce::from_slice(&envelope[2..HEADER_LEN]),
                    Payload {
                        msg: &envelope[HEADER_LEN..],
                        aad: &associated_data(kind, envelope[0], key_id),
                    },
                )
                .map_err(|_| UnknownSealedId)?;
            from_payload(&payload)
                .filter(|id| id.kind == kind)
                .ok_or(UnknownSealedId)
        }
    }

    fn associated_data(kind: SealedIdKind, version: u8, key_id: u8) -> Vec<u8> {
        let mut data = kind.prefix().as_bytes().to_vec();
        data.extend([version, key_id]);
        data
    }

    fn payload(id: &SealedId) -> Vec<u8> {
        let (owner_tag, environment_id, agent_id, owner_part) = match id.owner {
            SealedIdOwner::Agent {
                environment_id,
                agent_id,
                fingerprint,
            } => (AGENT_OWNER, environment_id, agent_id, fingerprint.0),
            SealedIdOwner::Tool {
                environment_id,
                agent_id,
                invocation_id,
            } => (TOOL_OWNER, environment_id, agent_id, invocation_id.0),
        };
        let mut payload = Vec::with_capacity(PAYLOAD_LEN);
        payload.push(owner_tag);
        payload.extend(environment_id.0.as_bytes());
        payload.extend(agent_id.0.as_bytes());
        payload.extend(owner_part.as_bytes());
        payload.push(match id.kind {
            SealedIdKind::Webhook => WEBHOOK,
            SealedIdKind::Promise => PROMISE,
        });
        payload.extend(id.number.to_be_bytes());
        payload
    }

    fn from_payload(payload: &[u8]) -> Option<SealedId> {
        if payload.len() != PAYLOAD_LEN {
            return None;
        }
        let uuid = |at: usize| Uuid::from_slice(&payload[at..at + 16]).ok();
        let environment_id = EnvironmentId(uuid(1)?);
        let agent_id = AgentId(uuid(17)?);
        if !agent_id.is_issued() {
            return None;
        }
        let owner = match payload[0] {
            AGENT_OWNER => SealedIdOwner::Agent {
                environment_id,
                agent_id,
                fingerprint: AgentFingerprint(uuid(33)?),
            },
            TOOL_OWNER => SealedIdOwner::Tool {
                environment_id,
                agent_id,
                invocation_id: InvocationId(uuid(33)?),
            },
            _ => return None,
        };
        let kind = match payload[49] {
            WEBHOOK => SealedIdKind::Webhook,
            PROMISE => SealedIdKind::Promise,
            _ => return None,
        };
        let number = u64::from_be_bytes(payload[50..].try_into().ok()?);
        Some(SealedId::new(owner, kind, number))
    }
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use test_r::test;
    use uuid::Uuid;

    const KINDS: [SealedIdKind; 2] = [SealedIdKind::Webhook, SealedIdKind::Promise];

    fn agent_owner() -> SealedIdOwner {
        SealedIdOwner::Agent {
            environment_id: EnvironmentId(Uuid::from_u128(
                0x0e11_0000_0000_4000_8000_0000_0000_0001,
            )),
            agent_id: AgentId::from_parts(0x0a17_0001, 0x0001_2345_6789_abcd_ef01_2345),
            fingerprint: AgentFingerprint(Uuid::from_u128(
                0xf19e_0000_0000_4000_8000_0000_0000_0002,
            )),
        }
    }

    fn tool_owner() -> SealedIdOwner {
        SealedIdOwner::Tool {
            environment_id: EnvironmentId(Uuid::from_u128(
                0x0e22_0000_0000_4000_8000_0000_0000_0003,
            )),
            agent_id: AgentId::from_parts(0x0a17_0002, 0x0003_fedc_ba98_7654_321f_edcb),
            invocation_id: InvocationId(Uuid::from_u128(0x1a40_0000_0000_4000_8000_0000_0000_0004)),
        }
    }

    fn ring(key_id: u8, key_byte: u8) -> SealingKeyRing {
        SealingKeyRing::new([(key_id, [key_byte; 32])]).unwrap()
    }

    fn text_of(kind: SealedIdKind, envelope: &[u8]) -> String {
        format!("{}{}", kind.prefix(), base62::encode(envelope))
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    #[test]
    fn a_sealed_id_round_trips_its_owner_kind_and_number() {
        let ring = ring(1, 0x11);
        for id in [
            SealedId::new(agent_owner(), SealedIdKind::Webhook, 0),
            SealedId::new(agent_owner(), SealedIdKind::Promise, 0x0123_4567_89ab_cdef),
            SealedId::new(tool_owner(), SealedIdKind::Promise, u64::MAX),
            SealedId::new(tool_owner(), SealedIdKind::Webhook, 3),
        ] {
            let text = ring.seal(&id).unwrap();
            assert_eq!(ring.open(id.kind(), &text), Ok(id), "{text}");
        }
    }

    #[test]
    fn a_changed_truncated_or_foreign_id_does_not_open() {
        let ring = ring(1, 0x11);
        let id = SealedId::new(agent_owner(), SealedIdKind::Webhook, 7);
        let text = ring.seal(&id).unwrap();
        let envelope = envelope(SealedIdKind::Webhook, &text).unwrap();

        for position in 0..envelope.len() {
            let mut changed = envelope.clone();
            changed[position] ^= 0x01;
            assert_eq!(
                ring.open(
                    SealedIdKind::Webhook,
                    &text_of(SealedIdKind::Webhook, &changed)
                ),
                Err(UnknownSealedId),
                "byte {position}"
            );
        }

        let body = text.strip_prefix("webhook_").unwrap();
        let last = body.len() - 1;
        for changed in [
            format!("webhook_{}", &body[..last]),
            format!("webhook_{}", &body[1..]),
            format!("{text}0"),
            format!(
                "webhook_{}{}",
                &body[..last],
                if body.ends_with('1') { '2' } else { '1' }
            ),
            text_of(SealedIdKind::Webhook, &envelope[..envelope.len() - 1]),
            "webhook_".to_string(),
            String::new(),
        ] {
            assert_eq!(
                ring.open(SealedIdKind::Webhook, &changed),
                Err(UnknownSealedId),
                "{changed}"
            );
        }

        let other_installation = self::ring(1, 0x22);
        assert_eq!(
            other_installation.open(SealedIdKind::Webhook, &text),
            Err(UnknownSealedId)
        );
        assert_eq!(
            ring.open(
                SealedIdKind::Webhook,
                &other_installation.seal(&id).unwrap()
            ),
            Err(UnknownSealedId)
        );
    }

    #[test]
    fn an_id_of_one_kind_does_not_open_as_the_other() {
        let ring = ring(1, 0x11);
        let webhook = ring
            .seal(&SealedId::new(agent_owner(), SealedIdKind::Webhook, 7))
            .unwrap();
        let promise = ring
            .seal(&SealedId::new(agent_owner(), SealedIdKind::Promise, 7))
            .unwrap();

        assert_eq!(
            ring.open(SealedIdKind::Promise, &webhook),
            Err(UnknownSealedId)
        );
        assert_eq!(
            ring.open(SealedIdKind::Webhook, &promise),
            Err(UnknownSealedId)
        );
        assert_eq!(
            ring.open(
                SealedIdKind::Promise,
                &webhook.replacen("webhook_", "promise_", 1)
            ),
            Err(UnknownSealedId)
        );
        assert_eq!(
            ring.open(
                SealedIdKind::Webhook,
                &promise.replacen("promise_", "webhook_", 1)
            ),
            Err(UnknownSealedId)
        );
    }

    #[test]
    fn after_a_rotation_new_ids_use_the_new_key_and_old_ids_still_open() {
        let old_key = (7, [0x11; 32]);
        let new_key = (3, [0x22; 32]);
        let before = SealingKeyRing::new([old_key]).unwrap();
        let rotated = SealingKeyRing::new([old_key, new_key]).unwrap();
        let old_id = SealedId::new(agent_owner(), SealedIdKind::Webhook, 1);
        let new_id = SealedId::new(tool_owner(), SealedIdKind::Promise, 2);

        let old_text = before.seal(&old_id).unwrap();
        let new_text = rotated.seal(&new_id).unwrap();

        assert_eq!(envelope(SealedIdKind::Webhook, &old_text).unwrap()[1], 7);
        assert_eq!(envelope(SealedIdKind::Promise, &new_text).unwrap()[1], 3);
        assert_eq!(rotated.open(SealedIdKind::Webhook, &old_text), Ok(old_id));
        assert_eq!(rotated.open(SealedIdKind::Promise, &new_text), Ok(new_id));
        assert_eq!(
            before.open(SealedIdKind::Promise, &new_text),
            Err(UnknownSealedId),
            "a ring without the new key does not open the new ID"
        );
        assert_eq!(
            SealingKeyRing::new([new_key])
                .unwrap()
                .open(SealedIdKind::Webhook, &old_text),
            Err(UnknownSealedId),
            "a ring without the old key does not open the old ID"
        );
    }

    #[test]
    fn a_key_ring_needs_keys_with_distinct_key_ids() {
        assert_eq!(
            SealingKeyRing::new(Vec::new()).err(),
            Some(SealingKeyRingError::Empty)
        );
        assert_eq!(
            SealingKeyRing::new([(7, [1; 32]), (3, [2; 32]), (7, [3; 32])]).err(),
            Some(SealingKeyRingError::DuplicateKeyId(7))
        );
    }

    #[test]
    fn an_owner_with_a_non_issued_agent_id_is_not_sealed() {
        let ring = ring(1, 0x11);
        let mut version_8_other_variant = *agent_owner().agent_id().0.as_bytes();
        version_8_other_variant[8] &= 0x3f;
        for agent_id in [
            Uuid::nil(),
            Uuid::from_u128(0x0a17_0001_0001_4345_8789_abcd_ef01_2345),
            Uuid::from_bytes(version_8_other_variant),
        ]
        .map(AgentId)
        {
            assert!(!agent_id.is_issued(), "{:?}", agent_id.0);
            for owner in [
                SealedIdOwner::Agent {
                    environment_id: agent_owner().environment_id(),
                    agent_id,
                    fingerprint: AgentFingerprint(Uuid::from_u128(5)),
                },
                SealedIdOwner::Tool {
                    environment_id: tool_owner().environment_id(),
                    agent_id,
                    invocation_id: InvocationId(Uuid::from_u128(6)),
                },
            ] {
                assert_eq!(
                    ring.seal(&SealedId::new(owner, SealedIdKind::Webhook, 1)),
                    Err(NonIssuedAgentId),
                    "{owner:?}"
                );
            }
        }
    }

    #[test]
    fn the_text_form_shows_no_owner() {
        let ring = ring(1, 0x11);
        let number = 0x0102_0304_0506_0708;
        for owner in [agent_owner(), tool_owner()] {
            let text = ring
                .seal(&SealedId::new(owner, SealedIdKind::Webhook, number))
                .unwrap();
            let envelope = envelope(SealedIdKind::Webhook, &text).unwrap();
            let third = match owner {
                SealedIdOwner::Agent { fingerprint, .. } => fingerprint.0,
                SealedIdOwner::Tool { invocation_id, .. } => invocation_id.0,
            };
            for uuid in [owner.environment_id().0, owner.agent_id().0, third] {
                assert!(!contains(&envelope, uuid.as_bytes()), "{uuid} in {text}");
                for form in [uuid.hyphenated().to_string(), uuid.simple().to_string()] {
                    assert!(!text.to_lowercase().contains(&form), "{form} in {text}");
                }
            }
            assert!(!contains(
                &envelope,
                &owner.agent_id().type_tag().to_be_bytes()
            ));
            assert!(!contains(&envelope, &number.to_be_bytes()));
        }
    }

    #[test]
    fn sealing_one_id_twice_gives_two_texts_that_both_open() {
        let ring = ring(1, 0x11);
        let id = SealedId::new(agent_owner(), SealedIdKind::Promise, 9);
        let first = ring.seal(&id).unwrap();
        let second = ring.seal(&id).unwrap();
        assert_ne!(first, second);
        assert_eq!(ring.open(SealedIdKind::Promise, &first), Ok(id));
        assert_eq!(ring.open(SealedIdKind::Promise, &second), Ok(id));
    }

    #[test]
    fn the_text_form_has_its_kind_prefix_base62_and_the_key_id() {
        let ring = ring(0x2a, 0x33);
        let mut widths = Vec::new();
        for kind in KINDS {
            for (owner, number) in [(agent_owner(), 0), (tool_owner(), u64::MAX)] {
                let text = ring.seal(&SealedId::new(owner, kind, number)).unwrap();
                let body = text.strip_prefix(kind.prefix()).unwrap();
                assert!(body.bytes().all(|c| c.is_ascii_alphanumeric()), "{text}");
                assert_eq!(envelope(kind, &text).unwrap()[1], 0x2a);
                for other in KINDS {
                    assert_eq!(SealedId::is_well_formed(other, &text), other == kind);
                }
                widths.push(text.len());
            }
        }
        widths.dedup();
        assert_eq!(widths.len(), 1, "every sealed ID has one width");

        let text = ring
            .seal(&SealedId::new(agent_owner(), SealedIdKind::Webhook, 1))
            .unwrap();
        let mut next_version = envelope(SealedIdKind::Webhook, &text).unwrap();
        next_version[0] += 1;
        let body = text.strip_prefix("webhook_").unwrap();
        for malformed in [
            text_of(SealedIdKind::Webhook, &next_version),
            format!("webhook_{}", &body[1..]),
            format!("webhook_-{}", &body[1..]),
            format!("webhook-{body}"),
            body.to_string(),
            "webhook_hook1".to_string(),
            "hook-1".to_string(),
        ] {
            assert!(
                !SealedId::is_well_formed(SealedIdKind::Webhook, &malformed),
                "{malformed}"
            );
        }
    }
}
