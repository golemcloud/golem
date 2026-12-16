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

use crate::repo::card_token::{
    CardTokenMetadata, CardTokenRecord, CardTokenRepo, CardTokenRepoError, sql_date_time,
};
use async_trait::async_trait;
use golem_common::base_model::authority::{CardTokenId, PresentedToken, SessionRef};
use golem_common::base_model::caller::Pair;
use golem_common::base_model::card::v2::{Bound, Card, CardId, SourceNetwork, Token};
use golem_common::model::Timestamp;
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::repo::{RepoError, SqlDateTime};
use rand::TryRngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use std::sync::Arc;

const PREFIX: &str = "golem_ct_";
const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// Base62 digits of the 256-bit random part. 62^43 is the smallest power of 62 above 2^256.
const PAYLOAD_LEN: usize = 43;
/// Base62 digits of the CRC32 of the random part's text.
const CHECKSUM_LEN: usize = 6;

#[derive(Debug, thiserror::Error)]
pub enum CardTokenError {
    #[error("The card does not carry the token permission")]
    NoTokenPermission,
    #[error("The card is revoked")]
    CardRevoked,
    #[error("The card has an unresolved self bound")]
    UnresolvedSelfBound,
    #[error("The card has ended")]
    CardEnded,
    #[error(
        "The token expiry must be after its issuance, within the card's time bounds and within the store's time range"
    )]
    InvalidExpiry,
    #[error(
        "The lent child has a time bound with digits below a millisecond, which the store cannot keep"
    )]
    TimeBoundPrecision,
    #[error("Only the tokens of a lent child end with an invocation")]
    NotLentChild,
    #[error("The revocation time is before 1970 or after the store's time range")]
    InvalidRevocationTime,
    #[error("The recovery record of the revocation could not be written")]
    RecoveryRecord(#[source] anyhow::Error),
    #[error(transparent)]
    Store(CardTokenRepoError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for CardTokenError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::NoTokenPermission
            | Self::CardRevoked
            | Self::UnresolvedSelfBound
            | Self::CardEnded
            | Self::InvalidExpiry
            | Self::TimeBoundPrecision
            | Self::NotLentChild
            | Self::InvalidRevocationTime
            | Self::RecoveryRecord(_)
            | Self::Store(_) => self.to_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

impl From<CardTokenRepoError> for CardTokenError {
    fn from(error: CardTokenRepoError) -> Self {
        match error {
            CardTokenRepoError::InternalError(error) => Self::InternalError(error),
            other => Self::Store(other),
        }
    }
}

error_forwarding!(CardTokenError, RepoError);

/// Writes the recovery record of a token revocation. The revocation commits its tombstone only
/// after this write succeeds, so a restore cannot bring back a token that was revoked.
///
/// A record is written ahead of its tombstone, so it can name a revocation that did not commit:
/// the tombstone write can fail, or a concurrent revocation can commit first with another time.
/// The store keeps the first committed tombstone, and a restore must reconcile records against it.
#[async_trait]
pub trait CardTokenRecoveryLog: Send + Sync {
    async fn record_revocation(
        &self,
        id: CardTokenId,
        revoked_at: Timestamp,
    ) -> Result<(), anyhow::Error>;
}

/// Writes no recovery record, so a restore to a point before a revocation brings the token back.
pub struct NoopCardTokenRecoveryLog;

#[async_trait]
impl CardTokenRecoveryLog for NoopCardTokenRecoveryLog {
    async fn record_revocation(&self, _: CardTokenId, _: Timestamp) -> Result<(), anyhow::Error> {
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct CardTokenOptions {
    pub expires_at: Option<Timestamp>,
    pub source_networks: Vec<SourceNetwork>,
    pub session: Option<SessionRef>,
}

/// A new token. Only this response holds the value; the store keeps its hash.
#[derive(Debug)]
pub struct CreatedCardToken {
    pub metadata: CardTokenMetadata,
    pub value: PresentedToken,
}

/// The card tokens of the 2.0 card model. A token value is `golem_ct_`, 43 base62 digits of a
/// 256-bit random number, and 6 base62 digits of the CRC32 of those 43 digits. The store keeps
/// the SHA-256 hash of the whole value.
///
/// The token of a lent child keeps the complete child card. The store keeps card times in whole
/// milliseconds, so `create` refuses a lent child whose time bound has digits below a millisecond.
/// `end_lent_child` ends the tokens of a lent child at the final outcome of its invocation.
///
/// The service checks only what the card itself says. Its callers check the maker's authority,
/// the card's live bounds and its confinement before a creation, and check the token and its
/// card on every use: a resolved token is a record, not authority.
pub struct CardTokenService {
    repo: Arc<dyn CardTokenRepo>,
    recovery: Arc<dyn CardTokenRecoveryLog>,
}

impl CardTokenService {
    pub fn new(repo: Arc<dyn CardTokenRepo>, recovery: Arc<dyn CardTokenRecoveryLog>) -> Self {
        Self { repo, recovery }
    }

    pub async fn create(
        &self,
        card: &Card,
        maker: Option<Pair>,
        options: CardTokenOptions,
    ) -> Result<CreatedCardToken, CardTokenError> {
        let now = Timestamp::now_utc();
        if !card.token_permission {
            return Err(CardTokenError::NoTokenPermission);
        }
        if card.revoked_at.is_some() {
            return Err(CardTokenError::CardRevoked);
        }
        let lent = matches!(card.id, CardId::Lent { .. });
        let mut card_end: Option<Timestamp> = None;
        for bound in &card.bounds {
            match bound {
                Bound::SelfBound => return Err(CardTokenError::UnresolvedSelfBound),
                Bound::Time(end) => {
                    if now >= *end {
                        return Err(CardTokenError::CardEnded);
                    }
                    if card_end.is_none_or(|earlier| *end < earlier) {
                        card_end = Some(*end);
                    }
                }
                Bound::Agent { .. } | Bound::Invocation(_) => {}
            }
        }
        if lent && !card.has_whole_millisecond_time_bounds() {
            return Err(CardTokenError::TimeBoundPrecision);
        }
        if options
            .expires_at
            .is_some_and(|expires_at| expires_at <= now)
        {
            return Err(CardTokenError::InvalidExpiry);
        }
        // The store keeps milliseconds, so the expiry is checked and returned as it is stored.
        let expires_at = options.expires_at.map(Timestamp::rounded);
        if let Some(expires_at) = expires_at
            && (expires_at <= now
                || card_end.is_some_and(|end| expires_at > end)
                || sql_date_time(expires_at).is_err())
        {
            return Err(CardTokenError::InvalidExpiry);
        }

        let value = generate_value()?;
        let token = Token {
            id: CardTokenId::new(),
            value_hash: value_hash(&value),
            card: card.id.clone(),
            maker,
            expires_at,
            source_networks: options.source_networks,
            session: options.session,
            revoked_at: None,
        };
        let lent_child = lent.then(|| card.clone());
        self.repo
            .insert(&CardTokenRecord::new(token.clone(), lent_child)?)
            .await?;
        Ok(CreatedCardToken {
            metadata: CardTokenMetadata {
                id: token.id,
                card: token.card,
                maker: token.maker,
                expires_at: token.expires_at,
                source_networks: token.source_networks,
                session: token.session,
                revoked_at: None,
            },
            value: PresentedToken::new(value),
        })
    }

    /// The token record of a presented value, revoked tokens included. A value that does not
    /// have the token form, or whose checksum fails, is refused before the store is read.
    pub async fn resolve(
        &self,
        value: &PresentedToken,
    ) -> Result<Option<CardTokenRecord>, CardTokenError> {
        let Some(value_hash) = checked_value_hash(value.value()) else {
            return Ok(None);
        };
        Ok(self.repo.get_by_value_hash(&value_hash).await?)
    }

    pub async fn list_by_card(
        &self,
        card: &CardId,
    ) -> Result<Vec<CardTokenMetadata>, CardTokenError> {
        Ok(self.repo.list_by_card(card).await?)
    }

    /// Writes the recovery record, then the token's tombstone. Returns whether this call wrote
    /// the tombstone. A token that is unknown or revoked when it is read writes nothing; a
    /// concurrent revocation that commits first leaves this call's record without a tombstone.
    /// The card does not change.
    pub async fn revoke(&self, id: CardTokenId) -> Result<bool, CardTokenError> {
        match self.repo.get(id).await? {
            Some(record) if record.token().revoked_at.is_none() => {}
            _ => return Ok(false),
        }
        self.revoke_at(id, &revocation_time(Timestamp::now_utc())?)
            .await
    }

    /// Writes the tombstone of every live token of a lent child at the time of its invocation's
    /// final outcome, with the recovery record of each, and returns how many tombstones this call
    /// wrote. A failure leaves the remaining tokens live; a retry skips the revoked tokens and ends
    /// the rest. A token created after the listing, and a token of another card that is bound to
    /// the invocation, get no tombstone from this call: the confinement and the invocation bounds
    /// of their cards end them at use.
    pub async fn end_lent_child(
        &self,
        child: &CardId,
        at: Timestamp,
    ) -> Result<usize, CardTokenError> {
        if !matches!(child, CardId::Lent { .. }) {
            return Err(CardTokenError::NotLentChild);
        }
        let at = revocation_time(at)?;
        let mut ended = 0;
        for token in self.repo.list_by_card(child).await? {
            if token.revoked_at.is_none() && self.revoke_at(token.id, &at).await? {
                ended += 1;
            }
        }
        Ok(ended)
    }

    async fn revoke_at(
        &self,
        id: CardTokenId,
        (revoked_at, stored): &(Timestamp, SqlDateTime),
    ) -> Result<bool, CardTokenError> {
        self.recovery
            .record_revocation(id, *revoked_at)
            .await
            .map_err(CardTokenError::RecoveryRecord)?;
        Ok(self.repo.revoke(id, stored).await?)
    }
}

/// The revocation time as the store keeps it, in milliseconds, and in its store form. The
/// recovery record gets the same time as the tombstone, and a time that the store cannot keep
/// is refused before the record is written.
fn revocation_time(at: Timestamp) -> Result<(Timestamp, SqlDateTime), CardTokenError> {
    if at < Timestamp::from(0) {
        return Err(CardTokenError::InvalidRevocationTime);
    }
    let rounded = at.rounded();
    let stored = sql_date_time(rounded).map_err(|_| CardTokenError::InvalidRevocationTime)?;
    Ok((rounded, stored))
}

fn generate_value() -> Result<String, CardTokenError> {
    let mut random = [0u8; 32];
    OsRng
        .try_fill_bytes(&mut random)
        .map_err(|error| anyhow::anyhow!("reading random bytes failed: {error}"))?;
    let payload = encode_payload(random);
    let mut value = String::with_capacity(PREFIX.len() + PAYLOAD_LEN + CHECKSUM_LEN);
    value.push_str(PREFIX);
    value.extend(payload.iter().map(|&digit| char::from(digit)));
    value.extend(checksum(&payload).iter().map(|&digit| char::from(digit)));
    Ok(value)
}

fn value_hash(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

/// The hash of a value in the token form, or `None` for any other text.
fn checked_value_hash(value: &str) -> Option<[u8; 32]> {
    let digits = value.strip_prefix(PREFIX)?.as_bytes();
    if digits.len() != PAYLOAD_LEN + CHECKSUM_LEN {
        return None;
    }
    let (payload, sum) = digits.split_at(PAYLOAD_LEN);
    (is_canonical_payload(payload) && sum == checksum(payload)).then(|| value_hash(value))
}

/// The big-endian number as exactly 43 base62 digits, with leading zero digits.
fn encode_payload(mut number: [u8; 32]) -> [u8; PAYLOAD_LEN] {
    let mut digits = [ALPHABET[0]; PAYLOAD_LEN];
    for digit in digits.iter_mut().rev() {
        let mut remainder = 0u32;
        for byte in number.iter_mut() {
            let acc = (remainder << 8) | u32::from(*byte);
            *byte = (acc / 62) as u8;
            remainder = acc % 62;
        }
        *digit = ALPHABET[remainder as usize];
    }
    digits
}

/// Whether the digits are base62 and name a number below 2^256.
fn is_canonical_payload(digits: &[u8]) -> bool {
    let mut number = [0u8; 32];
    for &digit in digits {
        let Some(mut carry) = ALPHABET.iter().position(|&c| c == digit).map(|d| d as u32) else {
            return false;
        };
        for byte in number.iter_mut().rev() {
            let acc = u32::from(*byte) * 62 + carry;
            *byte = acc as u8;
            carry = acc >> 8;
        }
        if carry != 0 {
            return false;
        }
    }
    true
}

fn checksum(payload: &[u8]) -> [u8; CHECKSUM_LEN] {
    let mut crc = crc32fast::hash(payload);
    let mut digits = [ALPHABET[0]; CHECKSUM_LEN];
    for digit in digits.iter_mut().rev() {
        *digit = ALPHABET[(crc % 62) as usize];
        crc /= 62;
    }
    digits
}

#[cfg(test)]
mod tests {
    use super::{checksum, encode_payload};
    use test_r::test;

    /// The same values that the store tests resolve, computed outside this code base.
    #[test]
    fn generation_writes_the_token_form() {
        let mut counting = [0u8; 32];
        for (index, byte) in counting.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let mut one = [0u8; 32];
        one[31] = 1;
        for (random, expected) in [
            (
                [0u8; 32],
                "00000000000000000000000000000000000000000002CZclj",
            ),
            (one, "00000000000000000000000000000000000000000010HNUPx"),
            (
                [0xff; 32],
                "yhjskwdA6OZ1AL1YmHWZWm8LLG7HjnuCA2j5rOw8Xp13sRzl1",
            ),
            (
                counting,
                "003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP",
            ),
        ] {
            let payload = encode_payload(random);
            let mut digits = payload.to_vec();
            digits.extend(checksum(&payload));
            assert_eq!(String::from_utf8(digits).unwrap(), expected);
        }
    }
}
