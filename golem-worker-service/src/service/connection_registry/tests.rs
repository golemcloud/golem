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
    let (revoked_token, kept_token) = (TokenId(Uuid::from_u128(20)), TokenId(Uuid::from_u128(21)));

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
