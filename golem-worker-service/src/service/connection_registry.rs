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
pub(crate) mod tests {
    use super::*;
    use futures::StreamExt;
    use golem_common::model::agent::RegistryInvalidationEvent;
    use golem_service_base::clients::registry::{
        RegistryInvalidationEventSubscriberConfig, RegistryInvalidationHandler,
    };
    use golem_service_base::clients::registry_subscription::{
        RegistrySubscriptionResponses, run_registry_subscription,
    };
    use golem_service_base::model::registry_lease::{
        RegistrySubscriptionRequest, RegistrySubscriptionResponse,
    };
    use std::time::Duration;
    use test_r::test;
    use uuid::Uuid;

    const WAIT: Duration = Duration::from_secs(5);

    struct NoCaches;

    #[async_trait::async_trait]
    impl RegistryInvalidationHandler for NoCaches {
        async fn on_event(&self, _event: RegistryInvalidationEvent) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_reload(&self, _through_event_id: u64) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// A lease state that a registry with no events keeps open, through the real subscription
    /// loop.
    pub(crate) async fn current_freshness() -> Arc<RegistryFreshness> {
        let freshness = Arc::new(RegistryFreshness::new());
        tokio::spawn({
            let freshness = freshness.clone();
            async move {
                run_registry_subscription(
                    "connection-registry-test",
                    &RegistryInvalidationEventSubscriberConfig::default(),
                    None,
                    freshness,
                    Arc::new(NoCaches),
                    |requests| async move {
                        // A heartbeat asks for a renewal, so a closed lease opens again.
                        let heartbeats = futures::stream::unfold((), |()| async {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            let heartbeat = RegistrySubscriptionResponse::Heartbeat {
                                committed_event_id: 0,
                                pending_fence_event_id: 0,
                            };
                            Some((Ok(heartbeat), ()))
                        });
                        let replies = requests.map(|request| {
                            Ok(match request {
                                RegistrySubscriptionRequest::Open { .. } => {
                                    RegistrySubscriptionResponse::ReloadRequired {
                                        committed_event_id: 0,
                                    }
                                }
                                RegistrySubscriptionRequest::Renew {
                                    renewal_id,
                                    applied_event_id,
                                } => RegistrySubscriptionResponse::LeaseGranted {
                                    renewal_id,
                                    through_event_id: applied_event_id,
                                    ttl: Duration::from_secs(3600),
                                },
                            })
                        });
                        let responses: RegistrySubscriptionResponses =
                            Box::pin(futures::stream::select(replies, heartbeats));
                        Ok(responses)
                    },
                )
                .await
            }
        });
        tokio::time::timeout(WAIT, freshness.wait_until_current())
            .await
            .expect("the test registry grants a lease");
        freshness
    }

    /// A registry of a service that holds no registry lease, for tests that open no connection.
    pub(crate) fn unleased_registry() -> Arc<ConnectionRegistry> {
        Arc::new(ConnectionRegistry::new(Arc::new(RegistryFreshness::new())))
    }

    pub(crate) async fn current_registry() -> ConnectionRegistry {
        ConnectionRegistry::new(current_freshness().await)
    }

    fn stored(n: u128) -> CardId {
        CardId::Stored(Uuid::from_u128(n))
    }

    fn register(
        registry: &ConnectionRegistry,
        cards: &[CardId],
        card_tokens: &[CardTokenId],
        account_token: Option<TokenId>,
    ) -> ConnectionRegistration {
        registry
            .register(registry.generation(), cards, card_tokens, account_token)
            .unwrap()
    }

    /// Serves `registration` until a removal cancels it, as a transport does.
    fn serve(registration: ConnectionRegistration) -> CancellationToken {
        let cancel = registration.cancellation();
        tokio::spawn(async move {
            registration.cancellation().cancelled().await;
            drop(registration);
        });
        cancel
    }

    fn is_empty(registry: &ConnectionRegistry) -> bool {
        let connections = registry.connections.lock().unwrap();
        connections.by_id.is_empty() && connections.by_admission.is_empty()
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn removals_close_only_the_connections_that_they_admitted() {
        let registry = current_registry().await;
        let (root, leaf, other) = (stored(1), stored(2), stored(3));
        let card_token = CardTokenId(Uuid::from_u128(10));
        let (revoked_token, kept_token) =
            (TokenId(Uuid::from_u128(20)), TokenId(Uuid::from_u128(21)));

        let under_root = serve(register(&registry, &[leaf, root.clone()], &[], None));
        let elsewhere = serve(register(&registry, &[other], &[card_token], None));
        let revoked = serve(register(&registry, &[], &[], Some(revoked_token)));
        let kept = serve(register(&registry, &[], &[], Some(kept_token)));
        // A card token and an account API token with the same UUID are different keys.
        let same_uuid = serve(register(&registry, &[], &[], Some(TokenId(card_token.0))));

        registry.close_card(&root).await;
        assert!(
            under_root.is_cancelled(),
            "an ancestor removal closes the leaf"
        );
        assert!(!elsewhere.is_cancelled());

        registry.close_card_token(card_token).await;
        assert!(elsewhere.is_cancelled());
        assert!(!same_uuid.is_cancelled());

        registry.close_account_token(revoked_token).await;
        assert!(revoked.is_cancelled());
        assert!(
            !kept.is_cancelled(),
            "one token revocation keeps the other tokens of the account"
        );
        assert!(!same_uuid.is_cancelled());
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn a_removal_returns_only_after_the_connection_stopped() {
        let registry = Arc::new(current_registry().await);
        let token = TokenId(Uuid::from_u128(1));
        let registration = register(&registry, &[], &[], Some(token));
        let cancel = registration.cancellation();

        let first = tokio::spawn({
            let registry = registry.clone();
            async move { registry.close_account_token(token).await }
        });
        let second = tokio::spawn({
            let registry = registry.clone();
            async move { registry.close_account_token(token).await }
        });
        tokio::time::timeout(WAIT, cancel.cancelled())
            .await
            .unwrap();
        tokio::task::yield_now().await;
        assert!(!first.is_finished(), "a cancel signal is not a stop");
        assert!(!second.is_finished());

        drop(registration);
        tokio::time::timeout(WAIT, first).await.unwrap().unwrap();
        tokio::time::timeout(WAIT, second).await.unwrap().unwrap();
        assert!(is_empty(&registry));
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn a_dropped_registration_releases_every_index_entry() {
        let registry = current_registry().await;
        let card = stored(1);
        let registration = register(
            &registry,
            &[card.clone(), card.clone(), stored(2)],
            &[CardTokenId(Uuid::from_u128(3))],
            Some(TokenId(Uuid::from_u128(4))),
        );
        let kept = register(&registry, std::slice::from_ref(&card), &[], None);
        drop(registration);
        {
            let connections = registry.connections.lock().unwrap();
            assert_eq!(connections.by_id.len(), 1);
            assert_eq!(connections.by_admission.len(), 1);
        }
        drop(kept);
        assert!(is_empty(&registry));
        // A removal without connections returns at once.
        tokio::time::timeout(WAIT, registry.close_card(&card))
            .await
            .unwrap();
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn a_removal_during_the_authorization_refuses_the_registration() {
        let registry = current_registry().await;
        let before = registry.generation();
        // The removal matches no connection: the connection in authorization is not registered.
        registry
            .close_account_token(TokenId(Uuid::from_u128(1)))
            .await;
        assert!(
            registry
                .register(before, &[], &[], Some(TokenId(Uuid::from_u128(1))))
                .is_err()
        );
        assert!(is_empty(&registry));
        // Control: an authorization that starts after the removal registers.
        let after = registry.generation();
        assert!(registry.register(after, &[], &[], None).is_ok());
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn a_lease_closure_during_the_authorization_refuses_the_registration() {
        let freshness = current_freshness().await;
        let registry = ConnectionRegistry::new(freshness.clone());
        let before = registry.generation();
        freshness.close();
        tokio::time::timeout(WAIT, freshness.wait_until_current())
            .await
            .expect("the next renewal opens the lease again");
        assert!(
            registry.register(before, &[], &[], None).is_err(),
            "a lease that opened again does not admit an authorization from before the closure"
        );
        assert!(is_empty(&registry));
        // Control: an authorization under the new lease registers.
        assert!(
            registry
                .register(registry.generation(), &[], &[], None)
                .is_ok()
        );
    }

    #[test]
    fn a_service_without_a_lease_refuses_every_registration() {
        let registry = ConnectionRegistry::new(Arc::new(RegistryFreshness::new()));
        assert!(
            registry
                .register(registry.generation(), &[], &[], None)
                .is_err()
        );
    }
}
