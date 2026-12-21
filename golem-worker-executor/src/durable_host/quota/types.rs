// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source Available License v1.1 (the "License");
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

use crate::services::quota::LeaseInterest;

use golem_common::model::OplogIndex;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::{HostRequest, HostResponse, QuotaTokenId};
use golem_common::model::quota::Reservation;
use golem_common::model::quota::ResourceName;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

/// Parameters needed to perform a deferred (lazy) lease acquire during replay.
#[derive(Clone)]
pub struct PendingAcquire {
    pub environment_id: EnvironmentId,
    pub resource_name: ResourceName,
    pub expected_use: u64,
    /// Most-recently replayed credit value (starts at 0 from the acquire entry,
    /// then updated by each replayed reserve/commit entry).
    pub last_credit: i64,
    /// Timestamp at which `last_credit` was recorded (from the replayed entry).
    pub last_credit_at: jiff::Timestamp,
}

/// State of the lease held by a `QuotaTokenEntry`.
#[derive(Clone)]
pub enum LeaseInterestHandle {
    /// Live mode: the acquire already happened and the `LeaseInterest` is live.
    Live(LeaseInterest),
    /// Replay mode: the acquire is deferred until the first `reserve` call.
    /// Credit state is kept up to date by each replayed reserve/commit entry.
    Pending(PendingAcquire),
}

/// Host state for a `golem:core/types@2.0.0` `quota-token` resource.
///
/// The resource's opaque table representation is
/// [`QuotaTokenHandleRep`](golem_schema::schema::wit::QuotaTokenHandleRep);
/// this entry is the real quota/lease state stored inside that erased payload.
pub struct QuotaTokenEntry {
    pub id: Option<QuotaTokenId>,
    pub lease: LeaseInterestHandle,
    pub terminal: Arc<tokio::sync::Mutex<()>>,
}

pub type QuotaTokenHandle = Arc<Mutex<QuotaTokenEntry>>;

#[derive(Default, Debug)]
pub(in crate::durable_host) struct QuotaReplayState {
    tokens: HashMap<QuotaTokenId, Weak<Mutex<QuotaTokenEntry>>>,
    pending: HashMap<QuotaTokenId, ReplayedQuotaCredit>,
}

impl QuotaReplayState {
    pub fn register(
        &mut self,
        id: QuotaTokenId,
        token: &QuotaTokenHandle,
        live_published: bool,
    ) -> Result<(), WorkerExecutorError> {
        if live_published {
            if !self.pending.contains_key(&id) {
                return Ok(());
            }
            self.prune_dropped();
        }
        if self.tokens.get(&id).and_then(Weak::upgrade).is_some() {
            return Err(WorkerExecutorError::runtime(format!(
                "duplicate quota token identity {id:?}"
            )));
        }
        if let Some(credit) = self.pending.remove(&id) {
            credit.apply(&mut token.lock().unwrap())?;
        }
        self.tokens.insert(id, Arc::downgrade(token));
        Ok(())
    }

    /// Forgets the tokens whose handles are gone. During replay an entry of a dropped token tells
    /// `apply` to ignore its later credit; once replay has published live, the registry keeps
    /// only live tokens, so it does not grow with the replayed history.
    pub fn prune_dropped(&mut self) {
        self.tokens.retain(|_, token| token.strong_count() > 0);
    }

    /// Prunes the dropped tokens when replay publishes live, and releases the table space that
    /// the replayed history needed. Later registrations prune without shrinking.
    pub fn publish_live(&mut self) {
        self.prune_dropped();
        self.tokens.shrink_to_fit();
        self.pending.shrink_to_fit();
    }

    pub fn apply(&mut self, credit: ReplayedQuotaCredit) -> Result<(), WorkerExecutorError> {
        let Some(id) = credit.token else {
            return Ok(());
        };
        match self.tokens.get(&id) {
            Some(token) => {
                if let Some(token) = token.upgrade() {
                    credit.apply(&mut token.lock().unwrap())?;
                }
            }
            None => {
                let pending = self.pending.entry(id).or_insert(credit);
                *pending = ReplayedQuotaCredit {
                    expected_use: credit.expected_use.or(pending.expected_use),
                    ..credit
                };
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::durable_host) struct ReplayedQuotaCredit {
    pub token: Option<QuotaTokenId>,
    pub expected_use: Option<u64>,
    pub credit: i64,
    pub at: jiff::Timestamp,
}

impl ReplayedQuotaCredit {
    fn apply(self, token: &mut QuotaTokenEntry) -> Result<(), WorkerExecutorError> {
        token.update_replayed_credit(self.credit, self.at)?;
        if let Some(expected_use) = self.expected_use {
            token.set_expected_use(expected_use);
        }
        Ok(())
    }

    pub fn from_end(
        function: &HostFunctionName,
        request: HostRequest,
        response: HostResponse,
    ) -> Result<Option<Self>, String> {
        let (token, expected_use, credit, seconds, nanos) = match (function, request, response) {
            (
                HostFunctionName::GolemQuotaTokenReserve,
                HostRequest::QuotaReserveRequest(req),
                HostResponse::QuotaReserveResult(res),
            ) => (
                req.token,
                None,
                res.credit_after,
                res.credit_at_seconds,
                res.credit_at_nanos,
            ),
            (
                HostFunctionName::GolemQuotaReservationCommit,
                HostRequest::QuotaCommitRequest(req),
                HostResponse::QuotaCommitResult(res),
            ) => (
                req.token,
                None,
                res.credit_after,
                res.credit_at_seconds,
                res.credit_at_nanos,
            ),
            (
                HostFunctionName::GolemQuotaTokenSplit,
                HostRequest::QuotaSplitRequest(req),
                HostResponse::QuotaSplitResult(res),
            ) => {
                let Ok(res) = res.result else { return Ok(None) };
                (
                    req.parent,
                    Some(res.parent_expected_use),
                    res.parent_credit,
                    res.credit_at_seconds,
                    res.credit_at_nanos,
                )
            }
            (
                HostFunctionName::GolemQuotaTokenMerge,
                HostRequest::QuotaMergeRequest(req),
                HostResponse::QuotaMergeResult(res),
            ) => (
                req.survivor,
                Some(res.expected_use),
                res.credit,
                res.credit_at_seconds,
                res.credit_at_nanos,
            ),
            _ => {
                return Err(format!(
                    "wrong request or response variant for {function:?}"
                ));
            }
        };
        let at = jiff::Timestamp::new(seconds, nanos)
            .map_err(|error| format!("invalid quota credit timestamp: {error}"))?;
        Ok(Some(Self {
            token,
            expected_use,
            credit,
            at,
        }))
    }
}

impl QuotaTokenEntry {
    pub fn live(interest: LeaseInterest) -> Self {
        Self {
            id: None,
            lease: LeaseInterestHandle::Live(interest),
            terminal: Default::default(),
        }
    }

    pub fn pending(
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        expected_use: u64,
        last_credit: i64,
        last_credit_at: jiff::Timestamp,
    ) -> Self {
        Self {
            id: None,
            terminal: Default::default(),
            lease: LeaseInterestHandle::Pending(PendingAcquire {
                environment_id,
                resource_name,
                expected_use,
                last_credit,
                last_credit_at,
            }),
        }
    }

    pub fn environment_id(&self) -> EnvironmentId {
        match &self.lease {
            LeaseInterestHandle::Live(interest) => interest.environment_id,
            LeaseInterestHandle::Pending(p) => p.environment_id,
        }
    }

    pub fn resource_name(&self) -> &ResourceName {
        match &self.lease {
            LeaseInterestHandle::Live(interest) => &interest.resource_name,
            LeaseInterestHandle::Pending(p) => &p.resource_name,
        }
    }

    pub fn expected_use(&self) -> u64 {
        match &self.lease {
            LeaseInterestHandle::Live(interest) => interest.expected_use,
            LeaseInterestHandle::Pending(p) => p.expected_use,
        }
    }

    pub fn set_expected_use(&mut self, expected_use: u64) {
        match &mut self.lease {
            LeaseInterestHandle::Live(interest) => {
                interest.expected_use = expected_use;
                interest.credit_rate =
                    expected_use as f64 * crate::services::quota::CREDIT_RATE_FACTOR;
                interest.max_credit = crate::services::quota::max_credit_for(expected_use);
            }
            LeaseInterestHandle::Pending(p) => {
                p.expected_use = expected_use;
            }
        }
    }

    /// Returns the current credit value (0 if acquire is still pending and no
    /// reserve/commit entries have been replayed yet).
    pub fn last_credit(&self) -> i64 {
        match &self.lease {
            LeaseInterestHandle::Live(interest) => interest.last_credit_value,
            LeaseInterestHandle::Pending(p) => p.last_credit,
        }
    }

    pub fn last_credit_at(&self) -> &jiff::Timestamp {
        match &self.lease {
            LeaseInterestHandle::Live(i) => &i.last_credit_value_at,
            LeaseInterestHandle::Pending(p) => &p.last_credit_at,
        }
    }

    /// Update the replayed credit state. Used during replay of reserve/commit entries.
    pub fn update_replayed_credit(
        &mut self,
        credit: i64,
        at: jiff::Timestamp,
    ) -> Result<(), WorkerExecutorError> {
        match &mut self.lease {
            LeaseInterestHandle::Live(_) => Err(WorkerExecutorError::runtime(
                "update replayed credit may not be called with a live lease interest",
            )),
            LeaseInterestHandle::Pending(p) => {
                p.last_credit = credit;
                p.last_credit_at = at;
                Ok(())
            }
        }
    }
}

/// Resource table entry for a `reservation` WIT resource.
pub struct ReservationEntry {
    pub reservation: Reservation,
    pub reserve_start: OplogIndex,
    pub token_id: Option<QuotaTokenId>,
    /// The token that funded the reservation. A reservation settles also after the guest has
    /// dropped, merged or transferred its token, so live execution and replay commit alike.
    pub token: QuotaTokenHandle,
    /// The table rep of the guest's token at the `reserve` call.
    pub token_rep: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    fn token() -> QuotaTokenHandle {
        Arc::new(Mutex::new(QuotaTokenEntry::pending(
            EnvironmentId::new(),
            ResourceName("calls".into()),
            71,
            0,
            jiff::Timestamp::UNIX_EPOCH,
        )))
    }

    fn token_id(created_at: u64) -> QuotaTokenId {
        QuotaTokenId::CreatedAt(OplogIndex::from_u64(created_at))
    }

    #[test]
    fn the_replay_registry_keeps_only_live_tokens_once_live() {
        let mut state = QuotaReplayState::default();
        let kept = token();
        for created_at in 1..=3 {
            state
                .register(token_id(created_at), &token(), false)
                .unwrap();
        }
        state.register(token_id(4), &kept, false).unwrap();
        // A long replayed history of tokens that the guest dropped.
        for created_at in 100..10_100 {
            state
                .register(token_id(created_at), &token(), false)
                .unwrap();
        }

        // During replay a dropped token stays registered, so its later credit is ignored.
        state
            .apply(ReplayedQuotaCredit {
                token: Some(token_id(2)),
                expected_use: None,
                credit: 9,
                at: jiff::Timestamp::UNIX_EPOCH,
            })
            .unwrap();
        assert!(
            state.pending.is_empty(),
            "the credit of a dropped token does not wait for a registration"
        );

        state.publish_live();
        assert_eq!(
            state.tokens.keys().copied().collect::<Vec<_>>(),
            vec![token_id(4)],
            "once live, the registry keeps only the tokens that are still held"
        );
        assert!(
            state.tokens.capacity() < 100,
            "publishing live releases the table that the replayed history needed, not {}",
            state.tokens.capacity()
        );
    }
}
