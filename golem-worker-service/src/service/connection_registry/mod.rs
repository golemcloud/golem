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

//! The open agent connections of this worker service, indexed by the cards and tokens that
//! admitted them. A registry event that removes a card or a token closes the connections that it
//! admitted, and returns only after they stopped serving.

use futures::FutureExt;
use futures::future::{Shared, join_all};
use golem_common::model::auth::TokenId;
use golem_common::model::authority::CardTokenId;
use golem_common::model::card::v2::CardId;
use golem_service_base::model::registry_lease::RegistryFreshness;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// A card or a token that admitted a connection. Card tokens and account API tokens are separate
/// keys, so the revocation of one never closes the connections of the other.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Admission {
    Card(CardId),
    CardToken(CardTokenId),
    AccountToken(TokenId),
}

struct Connection {
    admissions: Vec<Admission>,
    cancel: CancellationToken,
    stopped: Shared<oneshot::Receiver<()>>,
}

#[derive(Default)]
struct Connections {
    next_id: u64,
    /// Moves on every removal, also on one that matches no connection, because a connection that
    /// is still in authorization can depend on the removed card or token.
    removals: u64,
    by_id: HashMap<u64, Connection>,
    by_admission: HashMap<Admission, HashSet<u64>>,
}

impl Connections {
    fn remove(&mut self, id: u64) {
        let Some(connection) = self.by_id.remove(&id) else {
            return;
        };
        for admission in &connection.admissions {
            if let Some(ids) = self.by_admission.get_mut(admission) {
                ids.remove(&id);
                if ids.is_empty() {
                    self.by_admission.remove(admission);
                }
            }
        }
    }
}

pub struct ConnectionRegistry {
    freshness: Arc<RegistryFreshness>,
    connections: Arc<Mutex<Connections>>,
}

impl ConnectionRegistry {
    /// `freshness` is the lease state of this service's registry subscription.
    pub fn new(freshness: Arc<RegistryFreshness>) -> Self {
        Self {
            freshness,
            connections: Arc::default(),
        }
    }

    /// Note this before the authorization of a connection, and give it to `register`. It moves
    /// when the registry lease closes and when a removal runs.
    pub fn generation(&self) -> u64 {
        let connections = self.connections.lock().unwrap();
        // Both counters only grow, so their sum moves whenever one of them moves.
        self.freshness.generation() + connections.removals
    }

    /// Adds a connection that an authorization admitted. The authorization started at
    /// `generation_before_decision`. Refuses the connection when this service holds no registry
    /// lease, or when the lease closed or a removal ran since then, because the authorization can
    /// have used the removed authority. `cards_and_ancestors` holds every card that covers the
    /// connection and every ancestor of those cards.
    pub fn register(
        &self,
        generation_before_decision: u64,
        cards_and_ancestors: &[CardId],
        presenting_card_tokens: &[CardTokenId],
        account_token: Option<TokenId>,
    ) -> anyhow::Result<ConnectionRegistration> {
        let mut connections = self.connections.lock().unwrap();
        if !self.freshness.is_current() {
            anyhow::bail!("the worker service holds no registry lease");
        }
        if self.freshness.generation() + connections.removals != generation_before_decision {
            anyhow::bail!("the registry authority changed during the authorization");
        }
        let admissions: Vec<Admission> = cards_and_ancestors
            .iter()
            .cloned()
            .map(Admission::Card)
            .chain(
                presenting_card_tokens
                    .iter()
                    .copied()
                    .map(Admission::CardToken),
            )
            .chain(account_token.map(Admission::AccountToken))
            .collect();
        let id = connections.next_id;
        connections.next_id += 1;
        for admission in &admissions {
            connections
                .by_admission
                .entry(admission.clone())
                .or_default()
                .insert(id);
        }
        let cancel = CancellationToken::new();
        let (stopped_sender, stopped) = oneshot::channel();
        connections.by_id.insert(
            id,
            Connection {
                admissions,
                cancel: cancel.clone(),
                stopped: stopped.shared(),
            },
        );
        Ok(ConnectionRegistration {
            id,
            connections: self.connections.clone(),
            cancel,
            _stopped: stopped_sender,
        })
    }

    /// Closes the connections that `card_id` covers, also as an ancestor.
    pub async fn close_card(&self, card_id: &CardId) {
        self.close(Admission::Card(card_id.clone())).await
    }

    /// Closes the connections that `token_id` presented.
    pub async fn close_card_token(&self, token_id: CardTokenId) {
        self.close(Admission::CardToken(token_id)).await
    }

    /// Closes the connections that the account API token `token_id` admitted.
    pub async fn close_account_token(&self, token_id: TokenId) {
        self.close(Admission::AccountToken(token_id)).await
    }

    /// Closes every connection, and returns when all of them stopped serving. A reload calls it,
    /// because a reload does not show which cards or tokens the registry removed.
    pub async fn close_all(&self) {
        let stopped: Vec<_> = {
            let mut connections = self.connections.lock().unwrap();
            connections.removals += 1;
            connections
                .by_id
                .values()
                .map(|connection| {
                    connection.cancel.cancel();
                    connection.stopped.clone()
                })
                .collect()
        };
        join_all(stopped).await;
    }

    /// Cancels every connection that `admission` admitted, and returns when all of them stopped
    /// serving. Two removals that match one connection both wait for its single stop.
    async fn close(&self, admission: Admission) {
        let stopped: Vec<_> = {
            let mut connections = self.connections.lock().unwrap();
            connections.removals += 1;
            connections
                .by_admission
                .get(&admission)
                .into_iter()
                .flatten()
                .map(|id| {
                    let connection = &connections.by_id[id];
                    connection.cancel.cancel();
                    connection.stopped.clone()
                })
                .collect()
        };
        join_all(stopped).await;
    }
}

/// One registered connection. Its transport holds it while it serves. Dropping it removes the
/// connection and tells the waiting removals that the connection stopped.
pub struct ConnectionRegistration {
    id: u64,
    connections: Arc<Mutex<Connections>>,
    cancel: CancellationToken,
    _stopped: oneshot::Sender<()>,
}

impl ConnectionRegistration {
    /// Cancelled when a removal closes this connection. The transport then stops serving.
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }
}

impl Drop for ConnectionRegistration {
    fn drop(&mut self) {
        self.connections.lock().unwrap().remove(self.id);
    }
}

#[cfg(test)]
pub(crate) mod tests;
