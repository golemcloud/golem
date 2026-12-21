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

use crate::services::active_agents::ActiveAgents;
use crate::services::agent_types::AgentTypesService;
use crate::services::card::{CardService, CardState};
use crate::services::card_interest::{CardAuthorityRecoveryEpoch, CardAuthorityRecoveryFinalize};
use crate::services::component::ComponentService;
use crate::services::environment_state::EnvironmentStateService;
use crate::workerctx::WorkerCtx;
use golem_common::model::agent::RegistryInvalidationEvent;
use golem_common::model::card::CardId;
use golem_service_base::clients::registry::{RegistryInvalidationHandler, RegistryService};
use golem_service_base::model::registry_lease::RegistryFreshness;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub(crate) struct WorkerExecutorRegistryInvalidationHandler<Ctx: WorkerCtx> {
    active_agents: Arc<ActiveAgents<Ctx>>,
    card_service: Arc<dyn CardService>,
    component_service: Arc<dyn ComponentService>,
    environment_state_service: Arc<dyn EnvironmentStateService>,
    agent_types_service: Arc<dyn AgentTypesService>,
    card_authority: Arc<CardAuthorityRestorer<Ctx>>,
}

impl<Ctx: WorkerCtx> WorkerExecutorRegistryInvalidationHandler<Ctx> {
    pub async fn run(
        registry_service: Arc<dyn RegistryService>,
        active_agents: Arc<ActiveAgents<Ctx>>,
        card_service: Arc<dyn CardService>,
        component_service: Arc<dyn ComponentService>,
        environment_state_service: Arc<dyn EnvironmentStateService>,
        agent_types_service: Arc<dyn AgentTypesService>,
        shutdown_token: CancellationToken,
    ) {
        let freshness = Arc::new(RegistryFreshness::new());
        active_agents.require_registry_lease(freshness.clone());
        let card_authority = Arc::new(CardAuthorityRestorer::new(
            active_agents.clone(),
            card_service.clone(),
            freshness.clone(),
            shutdown_token.clone(),
        ));
        registry_service
            .run_registry_invalidation_event_subscriber(
                "worker-executor",
                Some(shutdown_token),
                freshness,
                Arc::new(Self {
                    active_agents,
                    card_service,
                    component_service,
                    environment_state_service,
                    agent_types_service,
                    card_authority,
                }),
            )
            .await;
    }
}

/// Keeps card authority closed after a registry reload until no revocation can be missing.
///
/// A reload means that revocations may have been missed, and running workers cached their
/// permissions as live. So a reload closes authority, checks every tracked card against the
/// registry again, and propagates the revoked ones. Authority reopens only when the
/// subscription also holds a lease again, so every committed event is applied. A lease loss
/// alone starts no restoration, because card authority reads the lease itself.
pub(crate) struct CardAuthorityRestorer<Ctx: WorkerCtx> {
    active_agents: Arc<ActiveAgents<Ctx>>,
    card_service: Arc<dyn CardService>,
    freshness: Arc<RegistryFreshness>,
    shutdown_token: CancellationToken,
}

impl<Ctx: WorkerCtx> CardAuthorityRestorer<Ctx> {
    pub(crate) fn new(
        active_agents: Arc<ActiveAgents<Ctx>>,
        card_service: Arc<dyn CardService>,
        freshness: Arc<RegistryFreshness>,
        shutdown_token: CancellationToken,
    ) -> Self {
        Self {
            active_agents,
            card_service,
            freshness,
            shutdown_token,
        }
    }

    /// Closes card authority and starts a restoration that reopens it. An older restoration
    /// finds its epoch stale and stops.
    pub(crate) fn restart(self: &Arc<Self>) {
        let epoch = self.active_agents.close_card_authority();
        let restorer = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = restorer.shutdown_token.cancelled() => {}
                _ = restorer.restore(epoch) => {}
            }
        });
    }

    async fn restore(&self, epoch: CardAuthorityRecoveryEpoch) {
        let mut retry_delay = Duration::from_millis(100);
        loop {
            if !self.active_agents.is_current_card_authority_recovery(epoch) {
                return;
            }
            let (interest_revision, card_ids) =
                self.active_agents.tracked_card_ids_with_revision().await;
            if !card_ids.is_empty() {
                let Some(revoked) = self.recheck(&card_ids).await else {
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = next_retry_delay(retry_delay);
                    continue;
                };
                if !revoked.is_empty() {
                    debug!(
                        card_count = revoked.len(),
                        "Registry reload re-check found revoked cards, notifying running workers"
                    );
                    self.active_agents.notify_revoked_cards(&revoked).await;
                }
            }
            loop {
                self.freshness.wait_until_current().await;
                match self
                    .active_agents
                    .finalize_card_authority_recovery(epoch, interest_revision, &self.freshness)
                    .await
                {
                    CardAuthorityRecoveryFinalize::Reopened => return,
                    CardAuthorityRecoveryFinalize::NoLease => {}
                    CardAuthorityRecoveryFinalize::InterestChanged => {
                        debug!(
                            "Card interests changed during card authority recovery; checking the new tracked set"
                        );
                        retry_delay = Duration::from_millis(100);
                        break;
                    }
                    CardAuthorityRecoveryFinalize::StaleEpoch => return,
                }
            }
        }
    }

    /// Checks the tracked cards against the registry. Returns the revoked ones, or `None` when
    /// the registry could not answer for every card.
    async fn recheck(&self, card_ids: &[CardId]) -> Option<Vec<CardId>> {
        match self.card_service.check_cards(card_ids.to_vec()).await {
            Ok(states) => {
                let revoked = revoked_cards_if_fully_revalidated(card_ids, &states);
                if revoked.is_none() {
                    warn!(
                        "Registry omitted or could not verify tracked cards after a reload; retrying"
                    );
                }
                revoked
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "Failed re-checking tracked cards after a registry reload; retrying"
                );
                None
            }
        }
    }
}

fn revoked_cards_if_fully_revalidated(
    card_ids: &[CardId],
    states: &HashMap<CardId, CardState>,
) -> Option<Vec<CardId>> {
    let mut revoked = Vec::new();
    for card_id in card_ids {
        match states.get(card_id) {
            Some(CardState::Live(card)) if card.card_id() == *card_id => {}
            Some(CardState::Live(_)) => return None,
            Some(CardState::Revoked) => revoked.push(*card_id),
            Some(CardState::Unknown) | None => return None,
        }
    }
    Some(revoked)
}

fn next_retry_delay(current: Duration) -> Duration {
    current.saturating_mul(2).min(Duration::from_secs(30))
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl<Ctx: WorkerCtx> RegistryInvalidationHandler
    for WorkerExecutorRegistryInvalidationHandler<Ctx>
{
    async fn on_event(&self, event: RegistryInvalidationEvent) -> anyhow::Result<()> {
        match &event {
            RegistryInvalidationEvent::DeploymentChanged { environment_id, .. } => {
                debug!(
                    environment_id = %environment_id,
                    "Received deployment changed event, invalidating environment caches"
                );
                self.component_service
                    .invalidate_current_deployed_metadata_for_environment(*environment_id)
                    .await;
                self.environment_state_service
                    .invalidate_environment(*environment_id)
                    .await;
                self.agent_types_service
                    .invalidate_environment(*environment_id)
                    .await;
            }
            RegistryInvalidationEvent::DomainRegistrationChanged { environment_id, .. } => {
                debug!(
                    environment_id = %environment_id,
                    "Received domain registration changed event, ignoring"
                );
            }
            RegistryInvalidationEvent::AccountTokensInvalidated { account_id, .. } => {
                debug!(
                    account_id = %account_id,
                    "Received account tokens invalidated event, ignoring"
                );
            }
            RegistryInvalidationEvent::EnvironmentPermissionsChanged {
                environment_id,
                grantee_account_id,
                ..
            } => {
                debug!(
                    environment_id = %environment_id,
                    grantee_account_id = %grantee_account_id,
                    "Received environment permissions changed event, ignoring"
                );
            }
            RegistryInvalidationEvent::SecuritySchemeChanged { environment_id, .. } => {
                debug!(
                    environment_id = %environment_id,
                    "Received security scheme changed event, ignoring"
                );
            }
            RegistryInvalidationEvent::RetryPolicyChanged { environment_id, .. } => {
                debug!(
                    environment_id = %environment_id,
                    "Received retry policy changed event, invalidating environment cache"
                );
                self.environment_state_service
                    .invalidate_environment(*environment_id)
                    .await;
            }
            RegistryInvalidationEvent::ResourceDefinitionChanged {
                environment_id,
                resource_definition_id,
                resource_name,
                ..
            } => {
                debug!(
                    environment_id = %environment_id,
                    resource_definition_id = %resource_definition_id,
                    resource_name = %resource_name,
                    "Received resource definition changed event, ignoring"
                );
            }
            RegistryInvalidationEvent::AgentSecretChanged { environment_id, .. } => {
                debug!(
                    environment_id = %environment_id,
                    "Received agent secret changed event, invalidating environment cache"
                );
                self.environment_state_service
                    .invalidate_environment(*environment_id)
                    .await;
            }
            RegistryInvalidationEvent::CardRevoked { card_ids, .. } => {
                let card_ids = card_ids.iter().copied().map(CardId).collect::<Vec<_>>();
                debug!(
                    card_count = card_ids.len(),
                    "Received card revocation event, recording revoked card ids"
                );
                self.card_service.record_revoked_cards(&card_ids).await;
                self.active_agents.notify_revoked_cards(&card_ids).await;
            }
            RegistryInvalidationEvent::ApplicationDeleted {
                application_id,
                account_id,
                app_name,
                environment_ids,
                ..
            } => {
                debug!(
                    application_id = %application_id,
                    account_id = %account_id,
                    app_name,
                    environment_count = environment_ids.len(),
                    "Received application deleted event, invalidating per-environment caches"
                );
                // Invalidate each environment individually using the provided UUIDs
                // rather than flushing all caches.
                for env_id in environment_ids {
                    self.component_service
                        .invalidate_all_metadata_for_environment(*env_id)
                        .await;
                    self.environment_state_service
                        .invalidate_environment(*env_id)
                        .await;
                    self.agent_types_service
                        .invalidate_environment(*env_id)
                        .await;
                    self.active_agents.unload_environment(*env_id).await;
                }
            }
            RegistryInvalidationEvent::EnvironmentDeleted {
                environment_id,
                app_name,
                env_name,
                ..
            } => {
                debug!(
                    environment_id = %environment_id,
                    app_name,
                    env_name,
                    "Received environment deleted event, invalidating environment caches"
                );
                self.component_service
                    .invalidate_all_metadata_for_environment(*environment_id)
                    .await;
                self.environment_state_service
                    .invalidate_environment(*environment_id)
                    .await;
                self.agent_types_service
                    .invalidate_environment(*environment_id)
                    .await;
                self.active_agents.unload_environment(*environment_id).await;
            }
            RegistryInvalidationEvent::AccountChanged { .. }
            | RegistryInvalidationEvent::WalletCardInstalled { .. }
            | RegistryInvalidationEvent::WalletCardUninstalled { .. }
            | RegistryInvalidationEvent::CardTombstoned { .. }
            | RegistryInvalidationEvent::CardTokenRevoked { .. }
            | RegistryInvalidationEvent::AccountTokenRevoked { .. }
            | RegistryInvalidationEvent::CardLimitChanged { .. }
            | RegistryInvalidationEvent::CardDeclarationsChanged { .. } => {}
        }
        Ok(())
    }

    async fn on_reload(&self, through_event_id: u64) -> anyhow::Result<()> {
        warn!(
            through_event_id,
            "Registry requires a reload, flushing all caches"
        );
        // The subscription closed card authority before it asked for the reload. The card
        // cache is cleared before the re-check starts, so the re-check reads the registry.
        self.component_service.invalidate_all().await;
        self.environment_state_service.invalidate_all().await;
        self.agent_types_service.invalidate_all().await;
        self.card_service.invalidate_all().await;
        self.card_authority.restart();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::services::golem_config::GolemConfig;
    use crate::test_registry_lease::ScriptedLease;
    use crate::workerctx::default::Context;
    use golem_common::model::OwnedAgentId;
    use golem_common::model::card::{Card, StoredCard};
    use golem_common::model::environment::EnvironmentId;
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_r::test;
    use tokio::sync::Semaphore;

    fn live_card(card_id: CardId) -> CardState {
        CardState::Live(Box::new(StoredCard::Concrete(Card {
            card_id,
            parent_ids: Vec::new(),
            lower_positive: Vec::new(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        })))
    }

    #[test]
    fn recovery_backoff_caps_at_thirty_seconds() {
        let mut delay = Duration::from_millis(100);
        for _ in 0..20 {
            delay = next_retry_delay(delay);
        }
        assert_eq!(delay, Duration::from_secs(30));
        assert_eq!(next_retry_delay(delay), Duration::from_secs(30));
    }

    #[test]
    fn recovery_requires_a_state_for_every_tracked_card() {
        let live = CardId::new();
        let missing = CardId::new();
        let states = HashMap::from([(live, live_card(live))]);

        assert_eq!(
            revoked_cards_if_fully_revalidated(&[live, missing], &states),
            None
        );
    }

    #[test]
    fn recovery_rejects_unknown_card_states() {
        let card_id = CardId::new();
        let states = HashMap::from([(card_id, CardState::Unknown)]);

        assert_eq!(
            revoked_cards_if_fully_revalidated(&[card_id], &states),
            None
        );
    }

    #[test]
    fn recovery_rejects_live_state_with_mismatched_card_id() {
        let requested = CardId::new();
        let returned = CardId::new();
        let states = HashMap::from([(requested, live_card(returned))]);

        assert_eq!(
            revoked_cards_if_fully_revalidated(&[requested], &states),
            None
        );
    }

    #[test]
    fn recovery_collects_revocations_after_full_revalidation() {
        let revoked = CardId::new();
        let live = CardId::new();
        let states = HashMap::from([(revoked, CardState::Revoked), (live, live_card(live))]);

        assert_eq!(
            revoked_cards_if_fully_revalidated(&[revoked, live], &states),
            Some(vec![revoked])
        );
    }

    /// Answers every card as live, one call per permit.
    struct GatedCards {
        permits: Semaphore,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CardService for GatedCards {
        async fn record_revoked_cards(&self, _card_ids: &[CardId]) {}

        async fn check_cards(
            &self,
            card_ids: Vec<CardId>,
        ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.permits.acquire().await.unwrap().forget();
            Ok(card_ids
                .into_iter()
                .map(|card_id| (card_id, live_card(card_id)))
                .collect())
        }
    }

    async fn until(condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the condition did not hold in time");
    }

    #[test]
    async fn a_lease_lost_during_the_reload_recheck_keeps_authority_closed_until_a_new_lease() {
        let config = GolemConfig::default();
        let shutdown = crate::services::shutdown::Shutdown::new();
        let active_agents = Arc::new(
            ActiveAgents::<Context>::new(
                &config.active_agents,
                &config.memory,
                &config.filesystem_storage,
                Arc::new(InitialAgentFilesService::new(Arc::new(
                    golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
                ))),
                &config.agent_status_flush,
                shutdown.token(),
            )
            .await
            .unwrap(),
        );
        let interest = active_agents
            .card_interest_index()
            .generation(OwnedAgentId::new(
                EnvironmentId::new(),
                &crate::test_agent_id("holder"),
            ));
        interest.activate(&[CardId::new()]).await;
        let index = active_agents.card_interest_index().clone();
        let cards = Arc::new(GatedCards {
            permits: Semaphore::new(0),
            calls: AtomicUsize::new(0),
        });
        let mut lease = ScriptedLease::start();
        lease.grant(Duration::from_millis(300)).await;
        let restorer = Arc::new(CardAuthorityRestorer::new(
            active_agents.clone(),
            cards.clone(),
            lease.freshness.clone(),
            shutdown.token(),
        ));

        // A reload starts the re-check, and the lease runs out while the registry answers.
        restorer.restart();
        assert!(!index.authority_is_open());
        until(|| cards.calls.load(Ordering::SeqCst) == 1).await;
        until(|| !lease.freshness.is_current()).await;
        cards.permits.add_permits(1);

        // The re-check ends, and without a lease the restoration keeps authority closed.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(index.authority_recovery_is_pending());

        lease.grant(Duration::from_secs(60)).await;
        tokio::time::timeout(Duration::from_secs(5), index.wait_until_authority_open())
            .await
            .expect("authority did not reopen after a new lease");
        assert_eq!(cards.calls.load(Ordering::SeqCst), 1);
        shutdown.token().cancel();
    }
}
